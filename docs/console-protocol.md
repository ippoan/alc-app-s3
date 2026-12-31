# ホストコンソール・プロトコル (正本)

USB Serial/JTAG 上の行指向テキストプロトコルの**仕様の正本**。
`ippoan/alc-app` (ブラウザ側) と、この repo の 5 機種すべてが従う。

**この repo の各所 (README.md / `docs/*.html` / 各 `console.rs`) にあった重複した
説明は、この 1 本を指す形に整理してある** (Refs ippoan/alc-app#353)。
機種識別の約束が `crates/atoms3-alarm/src/console.rs` の doc コメントの奥に
埋もれていたせいで、新しい機種 (測定台) を作った人に伝わらず、ブラウザ側が
「答えないこと」で機種を判定する応急処置に頼る羽目になった — 同じ穴を防ぐため、
**契約はここに 1 か所だけ書く**。

`.md` ファイルなので Pages (`assemble-pages` の `cp` 対象) には publish されない —
開発者向けの内部ドキュメント。利用者向けのインストーラ説明は `docs/*.html` 側
(機種固有の 2〜3 行 + このファイルへのリンク) に残す。

## 1. 行指向の約束

1 行 1 メッセージ (CR または LF で区切る)。ESP-IDF のログが同じコンソールに
混在するため、ホスト側は**既知の接頭辞の行だけ**を解釈すること:

```
OK  ERR  PONG  DEVICE  STATUS  EVT
```

CoreS3 (`cores3`) はこれに `FC1200` (RS232 パススルー) / `CFG` (設定
エクスポート) / `{` (BLE 測定データの JSON 行、
[ble-medical-gateway](https://github.com/ippoan/ble-medical-gateway) の
シリアル JSON 互換) が加わる。

タイムカード端末 (`timecard`) と CoreS3 (`cores3`) は `OTA` (シリアル OTA の応答、
§6) が加わる。

Vein Station の `vein` build (`timecard`) は `VEIN` (指静脈の特徴量、§4 の
`VEIN CAPTURE`) が加わる。**この行は 2 千文字を超える** (特徴量 0x448 バイトなら
2192 文字の 16 進。`VEIN ENROLL` の `VEIN RECORD` 行は最長 2069 文字) — ホストは行の長さで切り捨てないこと。

★ **ファームは応答行・`EVT ` 行を必ず改行から出す** (Refs ippoan/alc-app-s3#268)。
起動直後は ESP-IDF のログ行が途中でバイトを落とすことがあり、そこへ応答が
**連結**して既知の接頭辞から外れていた (実測: `…nfc: 待受開始 port=0` +
`EVT NFC_READY port=0`)。出口 3 か所 (`console::spawn_reader` /
`host_link::drain_buffer` / `evtlog::emit`) が
[`alc_hub_common::hostout`](../crates/hub-common/src/hostout.rs) を通すので、
ホストの行分割がそこで切ってくれる。**その結果、空行が 1 つ増えることがある** —
ホスト側は空行を読み飛ばすこと (3 本とも既にそうなっている)。

行の解析そのもの (純粋・ホストでテスト済み) は
[`crates/hub-core/src/protocol.rs`](../crates/hub-core/src/protocol.rs) の
`parse_line` が持つ。副作用 (NVS 保存・応答出力) は firmware 側が担う。

## 2. `DEVICE` — 機種の名乗り

```
DEVICE <kind> VER=<version> [BOARD=<board>] [CAPS=<語>[,<語>…]] FLAVOR=<flavor>
```

`CAPS=` (できること) は**指静脈を積む build (`timecard-vein` / `timecard-vein-gps`) と `timecard-c6`・`alarm` だけ**が付ける
(他の機種の名乗りは変わらない)。今の語は `CANCEL` (`VEIN CANCEL` を受ける) と `HCE` (`HCE VALUE` を受ける。
`timecard-vein-gps`・`timecard-c6`・`alarm`)。付かない古いファームに `VEIN CANCEL` を送ると `ERR VEIN: …` が返るので、ホストは
`CAPS` に語が無ければその命令を送らない。
`FLAVOR=` は常に末尾。

★ **ブラウザ側 (`ippoan/alc-app`) はこれで機種を識別する。先頭 2 トークン
(`DEVICE <kind>`) を変えないこと。** CoreS3 と VoiceS3R (警告デバイス・測定台)
は USB の VID/PID が同一 (0x303A:0x1001) で、USB 記述子では見分けられない。

`<kind>` の語彙 (auth-worker の `DEVICE_KINDS` の key と同じ):

| `<kind>` | 機種 |
|---|---|
| `cores3` | M5Stack CoreS3 / CoreS3 SE (運行者タブ) |
| `atoms3-print` | AtomS3 印刷ブリッジ |
| `timecard` | NFC タイムカード端末 |
| `alarm` | 警告デバイス (Atom VoiceS3R) |
| `bp-station` | 血圧計用 PC の測定台 (`atoms3-nfc` の VoiceS3R build) |
| `env` | 環境センサー端末 (Atom VoiceS3R + ENV III、Wi-Fi。`crates/atoms3-env`) |
| `fp001s` | FP001S 顔・手のひら静脈端末 (RP2354A、`crates/fp001s-rp2354`。ESP ではない。USB は CDC 2 本: コンソールと FP001S の UART そのまま)。FP008 でも同じファーム。コンソールの `IR` で FP008 の赤外線近接センサーの最新の値を返す: `IR VALUE=<n> THRESHOLD=<n> CURRENT=<n> AGE_MS=<ms> IRQ=<0\|1> RAW=<10 桁の 16 進>`、心拍がまだ無ければ `IR NONE IRQ=<0\|1>` (センサーの別ポートは 9600 の 5 バイト、バイト順はマニュアルに無く big-endian とみた。IRQ はモジュールの 5 番)。`DEVICE` は `BOARD=fp008\|fp001s` を付ける (IRQ のピンを一度でも 0 と見たら fp008)。FP008 では人感 (IRQ) の立ち上がりでファームが自分で照合を送り、`EVT PRESENCE 1\|0`・`EVT VERIFY START TIMEOUT_S=<n>`・`EVT VERIFY OK ID=<id> NAME=<名前>`・`EVT VERIFY NG RESULT=<n>` をコンソールに非同期で出す (ホストが 20 秒以内に UART へ書いていたら始めない)。FP008 では表示灯もファームが動かす: 待機中は青の暗い点滅、人感で緑、人感で始めた照合が OK なら赤を 2 回点滅 (ファームの LED の命令への返事は UART の素通しのポートに流さない) |

`BOARD=` は板種 (`cores3` / `cores3se`) が複数ある機種だけが足す。今のところ
CoreS3 だけ (`crates/hub-core/src/board.rs`)。板種は起動後に変わらないので、
状態ではなく名乗りの側に載せる。

`FLAVOR=` はビルド種別 (Refs #279)。**全機種が常に末尾に付ける** — ホストは
2 語目 (`<kind>`) を読み、それ以降は `KEY=` で拾うこと (語の位置や行末で
固定しない)。同じ `<kind>` でもビルドによって流し込むイメージが違うので、
シリアル OTA (§6) のホストはこれで選ぶ。語は各機種の crate が決める:

| `<flavor>` | ビルド |
|---|---|
| `cores3` | CoreS3 の LAN 版 (既定 feature) |
| `cores3-wifi` | CoreS3 の Wi-Fi 版 (`lan` feature 無し) |
| `cores3-dev` | CoreS3 の開発用 (LAN 版 + `mem-hud`。メモリ表示つき) |
| `atoms3-print` | 印刷ブリッジ |
| `timecard` | タイムカード端末 (LAN 版) |
| `timecard-station` | 同 `station` feature (Vein Station、LAN 無し) |
| `timecard-vein` | 同 `vein` feature (`station` + 指静脈) |
| `timecard-vein-gps` | 同 `vein-gps` feature (`vein` の PORT.A を Unit GPS にし、Unit NFC を中継基板の J6 (SDA=G38 / SCL=G39) へ移した版。NMEA を受けると `EVT GPS FIX …` / `EVT GPS NOFIX …` を出す) |
| `timecard-c6` | Station C6 (`crates/c6-station`、ESP32-C6。Vein Station から指静脈と音を除いたもの) |
| `alarm` | 警告デバイス |
| `bp-station` | 測定台 |
| `env` | 環境センサー端末 |
| `fp001s` | FP001S 端末 (`crates/fp001s-rp2354`) |

`cores3-dev` は `lan` と `mem-hud` の両方を持つビルドだけが名乗る (`mem-hud` で `lan` 無しは
`cores3-wifi`)。**この語が入る前の開発用ビルドが入っている機体は、新しい版を入れるまで
`cores3` を名乗り続ける** (機体側では直せない)。

全機種が [`handle_common`](#5-どこに実装が在るか) の共通実装 1 本で答えるので、
新しい機種を足すときもここに書き足す必要はない。

## 3. `STATUS` — いまの状態

`DEVICE` とは別物 — **名乗りではない**。機種ごとに中身が完全に違い、
共通実装 (`handle_common`) には**含まれない** (機種ごとの `console.rs` /
`host_link.rs` がそれぞれ答える)。応答例:

| 機種 | 応答例 |
|---|---|
| `cores3` | `STATUS LAN=0 RS232=1 BLE=0 WIFI=0 ROT=0 ALARM=idle/none/-/0` |
| `atoms3-print` | `STATUS LAN=1 IP=192.168.x.x PRINTER=host:9100 VER=…` |
| `timecard` | `STATUS LAN=1 IP=192.168.x.x VER=… CLOCK=1 EPOCH=…` (`vein` build は行末に ` ALARM=idle/none/-/0` を足す。下の ★) |
| `alarm` | `STATUS alarm state=idle cause=none hb_age_ms=1200 VER=…` |
| `env` | `STATUS WIFI=1 IP=192.168.x.x T=23.45 H=45.67 P=1013.25 QUEUED=0 SENT=12 TOKEN=1 MAC=0123456789ab VER=…` (読めない値は `-`) |
| `bp-station` | 持たない — `ERR UNSUPPORTED (bp-station)` |

★ 警告デバイスの `STATUS alarm …` は、**かつて先頭 2 トークンで機種識別に
使われていた名残り**。互換のため文字列は変えていないが、**識別は上の
`DEVICE` を見ること** — 新しい判定コードを `STATUS` の中身に依存させないこと。
CoreS3 の `STATUS LAN=…` も同様 (行頭は互換のため変えない)。

★ Vein Base (`timecard` の `vein` build) は、運行管理者席で Atom VoiceS3R の代わりに
**警告デバイスを兼ねる**。`HB OK` / `HB NG <reason>` / `HB OFF` に CoreS3 と同じく答え
(初回の `HB OK` で武装し、途切れたら鳴る。`HB OFF` は `OK HB OFF`、他は返信しない)、
鳴動の状態は `STATUS` 行末の `ALARM=…` (CoreS3 と同じ欄) で渡す。`EVT ALARM` の行は出さない。
ただし着信 (`call=1`) で鳴っているのを本体のボタンで止めたときだけ `EVT CALL_BUTTON` を 1 行出す
(ブラウザはこれを IT点呼 の着信に出る合図にする。VoiceS3R の `EVT ALARM` の alarming/call → muted/call と同じ瞬間。
`EVT ALARM` で始まる名前にしないのは、その行で機種を見分けるため)。
heartbeat を受けない機体 (キオスクの Vein Station) は武装しないので鳴らない

### 起動の報告 `EVT BOOT_REPORT` (`timecard` だけ、Refs ippoan/alc-app#1324)

`EVT BOOT_REPORT seq=<n> reset=<name> cause=<cause>`

| 欄 | 中身 |
|---|---|
| `seq` | 起動の通し番号 (10 進、起動ごとに 1 増え、電源を切っても残る)。保存に失敗した起動は `0` — 重複の判定に使わないこと |
| `reset` | 起動の理由 (`poweron` / `sw` / `panic` / `int_wdt` / `task_wdt` / `wdt` / `brownout` / `usb` …) |
| `cause` | 端末が自分の判断で再起動したときの理由。`usb_silence` = `HB …` が途切れて 5 分たった、`nfc_stall` = カードの読み取りが止まった。それ以外は `-` |

起動ごとに、`DEVICE`・`STATUS` 以外のコマンドを**最初に受けたとき**、その応答の前に 1 回だけ出す
(ポートを開いた直後の機種の判定の間に出すと、画面の記録に載らないため)。ほかのログの途中に
連結されることがあるので、行頭とは限らないものとして探すこと。

自分で再起動するのは次の 3 つ:

- **処理が止まった** (`vein` build): 鳴動ループが 60 秒回らなければ task WDT が再起動する (`reset=task_wdt cause=-`)
- **合図が途切れた** (`vein` build): この起動で受けた最後の `HB …` から 5 分。`EVT USB_SILENCE_REBOOT` を出して
  再起動する。一度も受けていない・`HB OFF` で解いた機体ではしない。`grace=<秒>` の猶予の間は数えず、
  OTA と指静脈の処理の間はせずに、終わってから 5 分を数え直す。再起動の後は未武装 (次の `HB …` まで鳴らない)
- **カードの読み取りが止まった**: `EVT NFC_STALL ms=<n>` を出して再起動する。**続けて 3 回まで**で、超えたら
  `EVT NFC_STALL_LIMIT count=<n> ms=<n>` を 1 行出して動き続ける。10 分続けて動くか、電源を入れ直すと 0 に戻る

## 4. 共通コマンド (どの機種が何に答えるか)

行の連結順は `spawn_reader` → `handle_common` → (`timecard` と `cores3` だけ
`handle_ota_serial`) → `handle_omron` → `handle_pair` → 機種固有分岐 → 最後まで
捌かれなければ `ERR UNSUPPORTED (<kind>)`。CoreS3 と `env` は Improv のバイナリフレームを
混ぜるので `spawn_reader` の代わりに `spawn_reader_improv` を使い、`CFG GET` / `CFG SET` /
`WIFI TEST` / `WIFI SCAN` (`WIFI SCAN [{"ssid":"…","rssi":-50,"auth":true},…]`、強い順に 20 件まで) を `handle_wifi_cfg` で捌く。以降の連結は同じ。

`env` だけが受けるもの: `ENV URL <https://…>` (送り先) と `ENV TOKEN <小文字 hex 64 文字>`
(端末の鍵) と `ENV WIFI {"rev":<番号>,"wifi":{"ssid":"…","password":"…"}}` (次に試す Wi-Fi)。
どれも `OK ENV` を返し、鍵とパスワードは応答にもログにも出さない。`ENV WIFI` は試し終えると
`EVT ENV_WIFI rev=<番号> ok=<0|1>` を出す (送信が受理されたときだけ 1。だめなら元の Wi-Fi に戻る)。

| コマンド | `handle_common` (全機種共通) |
|---|---|
| `PING` | `PONG` |
| `DEVICE` | 上記 §2 |
| `HEAP` / `HEAP DUMP` | ヒープ概況 / 詳細 |
| `LOG DUMP` | `.noinit` (または CoreS3 は PSRAM) リングの直近ログ |
| `AUTH SET/UNPAIR/STATUS/URL/TOKEN` | device credential 管理 (auth-worker `/device/pair` 系) |
| `AUTH TICKET` | 端末登録の一回券。**`cores3` のみ** (運行者 PWA が USB 越しに繋がるのはここだけ)、他は `ERR AUTH TICKET: unsupported` |
| `AUTH KEYGEN` / `AUTH PUBKEY` / `AUTH SIGN` / `AUTH SIGNBP` | 警告デバイス管理者認証用の ed25519 鍵 (Refs #205, #249) |
| `WS URL` / `WS STATUS` | cf-alc-recorder 常時接続の URL 上書き / 状態 |
| `VEIN CAPTURE` / `VEIN SAY <x>` / `VEIN FINGER?` / `VEIN CANCEL` / `VEIN ENROLL` / `VEIN IDENTIFY` / `VEIN SYNC …` / `VEIN AUTO …` / `VEIN TEST …` | `ERR VEIN: unsupported` — 指静脈を積む `vein` build だけがここを素通しして自前で答える (下記) |

`AUTH SIGN` / `AUTH SIGNBP` の応答 (Refs #205, #249, #269):

| 要求 | 応答 |
|---|---|
| `AUTH SIGN <nonce>` | `AUTH SIG <pubkey> <sig>` — 署名対象は `<nonce>` のみ (管理者ログイン)。**血圧計の状態に依らず常に答える** |
| `AUTH SIGNBP <nonce>` | `AUTH SIGBP <pubkey> <sig> BP=<1\|0>` — 署名対象は `<nonce>\|bp=<1\|0>` (キオスク端末認証) |
| `AUTH SIGN` / `AUTH SIGNBP` の nonce 不正 | `ERR AUTH: bad nonce` (小文字 hex 32 文字でない) |
| 鍵が無い | `ERR AUTH: no key` |
| `AUTH SIGNBP` で**ボンド状態をまだ確認できていない** | `ERR AUTH: bp not ready` (Refs #269) |

★ `ERR AUTH: bp not ready` は「血圧計なし」ではない。BLE スキャンが一度も
回っていない窓 (ホストが `port.open()` でチップをリセットした直後がこれに当たる)
では、既定値の `false` を `bp=0` として**署名しない** — 署名すると血圧計が
繋がっている端末が「無い」と鍵付きで申告し、法定の血圧記録を省く側へ倒れる。
ファームは上限付き (6 秒) で初回スキャンを待ってから、読めなければこれを返す。
BLE ループが一定時間 (約 5 分) 先頭に戻っていないときも、確認できていないと答える
(`ERR AUTH: bp not ready`。WS 下り command `bp_status` は `{"bp_read":false}`)。
このときは待たずに返す (Refs ippoan/alc-app#401)。
scan や GATT の待ちが戻らなくなる止まり方そのものは直していない — 止まったことがこの応答で分かるだけ。
**BLE を起こさない機 (警告デバイス / 印刷ブリッジ / AtomS3 Lite build /
`OMRON BP OFF`) は待たずに `BP=0` を返す** — そこでの `false` は未確認ではなく
確定した「血圧計なし」なので、ゲートに掛けない。
ホストは `ERR AUTH` を受けたら `AUTH SIGN` へフォールバックし、`bp_bonded` を
**付けずに**上流へ渡すこと (= 未確認を `bp=0` に潰さない)。

| コマンド | `handle_omron` / `handle_pair` (BLE 血圧計を積む機だけ) |
|---|---|
| `OMRON BP ON\|OFF` / `OMRON STATUS` | Omron 血圧計 (HEM-6231T) を拾うか。呼ぶのは `cores3` / `timecard` / `bp-station` |
| `PAIR [CLEAR] [<Unix 秒>]` | 血圧計のペアリングの受付を開く。同上 3 機種。登録は**機種ごとに 1 台**で、同じ機種を組むと前の 1 台と入れ替わり、別の機種の登録は残る (最大 8 台)。`CLEAR` を付けると先に BLE の全ボンドを消す (復旧用。古いファームは付けなくても全部消す)。時刻を添えると、時計がまだ合っていない機はその時刻に合わせ、日時が未設定の Omron 血圧計にペアリングのついでに日時を入れる (`EVT OMRON_PAIR clock ok\|kept\|nohost\|layout\|err`)。古いファームは時刻を無視する |
| `BP UNBOND` | 登録した血圧計のボンドを全部外す依頼 (Refs ippoan/alc-app#401)。応答は `OK BP UNBOND` (受理 = BLE ループへ依頼を出した) / `ERR BP UNBOND: busy` (OTA 中・点呼中で断った)。結果は `EVT BP_UNBOND ok\|none\|err` で**非同期に**出る (BLE ループの次の周で処理するので `OK` の直後とは限らない)。`PAIR CLEAR` との違い = 体温計などのボンドは残し、ペアリング受付も開かない。**`cores3` だけ** (CoreS3 固有分 `host_link.rs` が捌く。他機は `ERR UNSUPPORTED (<kind>)`) |
| `CRASH TEST abort\|fault` | **開発用ビルド (`FLAVOR=cores3-dev`) の `cores3` だけ**が受ける試験の口 (Refs ippoan/alc-app#403)。`OK CRASH TEST <種類>` を返してから、C の `abort()` を呼ぶ (`abort`) / 不正な番地へ書き込んで CPU 例外を起こし (`fault`)、**わざと落ちて再起動する**。次の起動で `EVT BOOT reset=panic` の前後に `EVT CRASH_INFO …` (README の送信イベントの表) が出ることを確かめるためのもの。ほかの引数は `ERR CRASH TEST`。ほかのビルド・機種はこの口を持たず、今までどおり `ERR 不明なコマンド: CRASH` |

指静脈 (Vein Station の `vein` build = `timecard` + `--features vein`、
ippoan/vein-match#20)。**モジュールは実機で未確認** — 手順は
[`crates/hub-core/src/vein.rs`](../crates/hub-core/src/vein.rs) の doc:

| 要求 | 応答 |
|---|---|
| `VEIN CAPTURE` | 成功: **1 行で** `VEIN CHARA <hex>` (モジュールの登録データ (1:N のテンプレート、先頭 `DEEDDEED`) から取り出した 0xBDBD の特徴量 1 件の大文字 16 進。常に 0x448 バイト = 2192 文字。取り出せなければ `READ_FAIL`)。失敗: `ERR VEIN <reason>` |
| `VEIN SAY PLACE\|AGAIN\|ENROLLED\|FAILED` | 案内音声 (「指を置いてください」/「もう一度置いてください」/「登録完了しました」/「読み取れませんでした」) を鳴らし `OK VEIN SAY <x>`。スピーカーが起きていなければ `ERR VEIN NO_SPEAKER` |
| `VEIN FINGER?` | 指の有無を 1 回だけ問い合わせる: `VEIN FINGER 1` (有る) / `VEIN FINGER 0` (無い) / `ERR VEIN UNSUPPORTED` (モジュールが `01 10` = コマンド非対応を返した) / `ERR VEIN <reason>` (下の `<reason>`)。**実機で指の状態コマンドが通るかを確かめる口** (下の「指の見張り」) |
| `VEIN ENROLL <id> [<本数>]` | **本番の登録** (照合をモジュールで行う M-b、ippoan/alc-app#436)。`<id>` は **10〜100** (下の「ID の分け方」)。`<本数>` は撮るテンプレートの数で **1〜6** (この機種の 1 人あたりの枠。記録は本数によらず 8156 バイト)、省略すると 4。範囲外・数字でないもの・余分な引数は `ERR VEIN: ENROLL は <ID 10〜100> [<本数 1〜6>] です`。`EVT VEIN PLACE` の合計はこの本数になる。手順: 接続 → `<id>` を CLEAR → ENROLL (**撮り直しは待たない** — 下の `EVT VEIN AGAIN`。モジュールには `bData[10]` = 2 を渡す)。**テンプレートは 4 本** (`bData[5]` = 4。メーカーの試験ソフトは 3 本、仕様書は「最大 3 本」と書くがこの機種は 4 本を受け付ける) — 読み取りの作業用は 1 本のまま。撮るたびに「離して」→ 置き直しがあり、撮れるたびにビープが鳴る。どこかで撮り直しになれば登録ごと `ERR VEIN RC=11` (`09` なら `RC=09`) で終わる) → READ_ENROLL + READ_DATA で記録全体 (実機 8156 バイト、先頭 `DEEDDEED`) を読む。**登録の後の確認の照合はしない** (仕様は「最初の登録は 4 回置く」。同じ指かはモジュールが撮影ごとに見る、`01 09` なら失敗)。置き直しのたびに端末が「もう一度置いてください」を鳴らし、`EVT VEIN PLACE <回目> <合計>` (回目は撮影の 2〜4 枚目 = モジュールが次の指を待ち始めたとき、合計は 4) を 1 行出す。成功: 記録を 1024 バイトずつ `VEIN RECORD <id> <offset> <大文字 16 進>` (1 行最長 2069 文字。8156 バイトなら 8 行) で出し、最後に `VEIN RECORD <id> END <総バイト数>`。**行はモジュールから全部読み終えてから続けて出す** (途中に `ERR` は挟まらない)。ホストは END を見てから offset の連続と総バイト数を確かめて使う。登録の後で記録を読めなかったら `<id>` を CLEAR してから `ERR VEIN <reason>` (渡せない登録をモジュールに残さない)。`ERR VEIN RETAKE` はもう出さない。4 回置くので応答まで最長 1 分ほど。**撮れても撮れなくても (指が無い `NO_FINGER`・`RC=<hex>` の失敗も)、結果の行の前に `VEIN CAPLOG <撮影の行>` を 1 行出す** (登録の後に読む動作記録のうち、最後に `UserId <id>,` で撮り始めた行より後の `Gray` / `Ir` / `Expose` (露出) / `bH=` / `bL=` / `CHECK FINGER` / `WaitFinger` / `error!` / `RECV PACKET` / `lineW` / `XG_Create` を含む行。撮り直しで長くなるので 400 文字を超えたら後ろを残す。画面が置き方の案内 (暗い・明るすぎる) に使う。モジュールが応答しなかった回・印か撮影の行が無い回は出さない) |
| `VEIN IDENTIFY` | **本番の照合**。モジュールの 1:N 照合 (VERIFY `0`、§2.2.21) を 1 回行う。**VERIFY の前に指の状態を 50ms ごとに問い合わせ、「有る」を見てから 200ms 待つ** (触れた瞬間に撮ると置ききる前になり、点数の付かない落ち方が増えた。非対応・失敗なら待たずに送る。指が来なければ指待ちの時間ほどで諦めてそのまま送る)。指を待つ途中経過 (置いて・離して) は読み取りと同じに扱う。当たれば `VEIN IDENTIFIED <id>` (最終応答の `bData[1..5]` LE)。**照合の直後 (当たっても外れても) にモジュールの動作記録 (GET_DEBUG `0x26` → READ_DATA 種別 `0x26`、4096 バイトの文字。`VEIN TEST RAW` で読めていたもの) を 1 回だけ読み**、**最後の照合の塊 (最後の `PS_GenChar OK` の行より後) だけ**から点数を読み、読めれば `VEIN IDENTIFIED <id> SCORE=<点数> TH=<s1> VIA=FV|FP THS=<s0>,<s1>,<s2>` と続ける (記録は起動からの追記。実機の塊は、静脈で一致なら `1:1->A:<id>, <n>,<s0>,<s1>,<s2>,<点数>` / `PS_Search OK:FV=<id>(<id>),FP=<id>` / `USER:<id>, th[s0, s1, s2], ...`、指紋互換だけで一致なら `->A:` の行が無く `PS_Search OK:FV=0(0),FP=<id>` / `th[0, 0, 0]`。点数は `->A:` の行の ID の後ろの 5 つ目 (1:N は `1:N->A:<id>, <n>,<s0>,<s1>,<s2>,<点数>,<1>` と点数の後ろにもう 1 つ付く) で、無ければ 0。VIA は `PS_Search` の FV が当たった ID なら FV、FP だけなら FP。合格線が 3 段のどれかは未確定 (68 点が th[57, 67, 78] で静脈で通った) なので TH は真ん中、THS で全部出す)。記録が返らない・読めない形なら付け足さず今までの行のまま (待ちは 300ms ずつに縮め、失敗したら入力を捨てる。読み出しで応答が 0.7 秒ほど遅れる)。古いアプリは先頭の `<id>` だけ読めばよい。**指紋互換の層だけで当たった回 (動作記録の経路が `VIA=FP`) は不一致として `VEIN NOMATCH FPHIT=<id>` に当たりと同じ点数 (` SCORE=… TH=… VIA=FP THS=…`) を付けて返す** (静脈の点数が 0 の当たりで、2026-12-09 に本番で別人と取り違えた。ippoan/alc-app#861。動作記録が読めない・経路が分からない回は今までどおり当たり)。不一致 (`01 0C`) は `VEIN NOMATCH`。記録が読めれば、最後の塊の `->A:` の行 (どの ID でも) のうち点数が最も高いものを ` BEST=<id> SCORE=<点数> THS=<s0>,<s1>,<s2>` と続け (閾値は `->A:` の行の点数の前の 3 つ)、`->A:` の行が 1 つも無ければ (静脈が点数の段階まで進まなかった) ` SCORE=0` を続ける。**動作記録が読めた回は、当たり外れに関係なく応答の行の前に `VEIN MATCHLOG <最後の塊の行を ` \| ` でつないだもの>` を 1 行出す** (表示できる ASCII だけ、400 文字で切る。塊の形と、静脈で当たった回にモジュールが当たった枠の学習記録へ書き足した跡 (`2-NO:<n>` / `WriteUpdate:`) を後から読むため。記録が読めない・塊が無いときは出さない。照合の応答を待つ側は接頭辞で待つので読み飛ばせばよい)。`01 10` は `ERR VEIN UNSUPPORTED`、ほかは `ERR VEIN <reason>`。`KEEP` 以外の引数を付けると `ERR VEIN: IDENTIFY は引数なしか KEEP [ALL|LATE] です`。撮り直しは待たない (`EVT VEIN AGAIN <理由>` を 1 回出して `ERR VEIN RC=<理由>`) |
| `VEIN IDENTIFY KEEP` | **本番の「撮って照合」** (免許証で本人が決まった後、置いた 1 回の指をその端末の記録に足すために使う)。照合 (VERIFY) でモジュールが撮った指は外へ出せない (`GET_CHARA 0x28` は `01 10`) ので、**同じ 1 回の置き方で先に撮ってから照合する**: 接続 → GET_SYSTEM_INFO で重複登録の検査 (`bData[7]`) を読み、入っていれば SET_DUP_CHECK `0x09` で切る (本人の記録が入っていると撮影が `0A` で捨てられるため) → 作業用 ID 1 を消して 1 本撮る (置かれている指をそのまま撮る) → READ_ENROLL → **作業用 ID 1 を消す** (残すと照合が撮ったばかりの写しに当たる) → **指を離させずに** 1:N 照合 (VERIFY `0`) → 重複登録の検査を元に戻す (途中で失敗しても戻す)。**途中の「離して」は鳴らさず、当たったときだけ最後に 1 回鳴らす** (撮影の後に鳴らすと照合の前に指が離れる。動作記録はこの前に読み、指紋互換の層だけの当たり (`VEIN NOMATCH FPHIT=<id> …`) は外れと同じに扱う)。外れたときは鳴らさない (ホストが `VEIN SAY AGAIN` / `FAILED` を決める)。当たれば撮った記録を `VEIN RECORD 1 <offset> <hex>` … `VEIN RECORD 1 END <総バイト数>` で出し、続けて `VEIN IDENTIFY` と同じ結果の行 (`VEIN IDENTIFIED <id> …`、点数・`VEIN MATCHLOG` の扱いも同じ)。不一致 (`VEIN NOMATCH FPHIT=<id> …` を含む) は記録を出さずに `VEIN NOMATCH …`。**当たっても外れても、最初に `VEIN CAPLOG <撮影の行を ` \| ` でつないだもの>` を 1 行出す** (照合の後に読む動作記録のうち、KEEP が始まった印 (`Set DuCheck:0`、重複登録の検査が元から切れていれば `UserId 1,`) より後の `Gray` / `Ir` / `Expose` (露出) / `bH=` / `bL=` / `CHECK FINGER` / `WaitFinger` / `error!` / `RECV PACKET` / `lineW` / `XG_Create` を含む行。2 回の撮影 (作業用 ID への 1 本と照合) の明るさを、当たった回と外れた回で比べるため。表示できる ASCII だけ、400 文字で切る。印か撮影の行が無ければ出さない。`VEIN MATCHLOG` の塊は照合の特徴量を作った後からなので撮影の行が入らない)。`KEEP` 以外の引数は `ERR VEIN: IDENTIFY は引数なしか KEEP [ALL|LATE] です`。設定が読めない (`01 10`) と `ERR VEIN UNSUPPORTED` |
| `VEIN IDENTIFY KEEP ALL` | **試験用**。`VEIN IDENTIFY KEEP` と同じ手順で、**外れても** (`VEIN NOMATCH FPHIT=<id> …` の回も) 撮った記録 (`VEIN RECORD 1 …` … `END`) を出してから `VEIN NOMATCH …` を返す。同じ 1 回の撮影を、モジュールの判定とホスト側の照合で比べるために使う (alc-app の影の照合: 判定はモジュールのまま、ブラウザが同じ撮影を本人と他の人の記録で照合して点数を残す)。知らない古いファームは `ERR VEIN: IDENTIFY は引数なしか KEEP です` を返すので、アプリは `KEEP` に戻す |
| `VEIN IDENTIFY KEEP LATE` | **本番の「照合を先、撮影を後ろ」** (誰でも照合 = 1:N の認証ログ用。2026-11-11 の実測で `KEEP ALL` は撮影 → 照合の順のため、指を置いてから結果まで 2.8〜4.0 秒、素の `IDENTIFY` は 1.2〜1.8 秒だった)。手順: 接続 → 指が置ききるのを待つ (`VEIN IDENTIFY` と同じ) → GET_SYSTEM_INFO で重複登録の検査を読み、入っていれば切る → 1:N 照合 (VERIFY `0`) → 動作記録を読む → **ここで結果の行を出す** (`VEIN CAPLOG <照合の撮影の行>` → `VEIN IDENTIFY` と同じ結果の行。CAPLOG は最後の `PS_GenChar OK` の直前の、接続・重複の切り替え・前の照合の終わりの行より後の撮影の行。区切りか撮影の行が無ければ出さない) → **当たった回だけ**: 指の状態を問い合わせ、乗っていれば (非対応なら試しに) 作業用 ID 1 に 1 本撮る (指待ち 2 秒、途中の案内は鳴らさない) → **撮影が済んだ合図 (モジュールの「離して」) で「離して」を 1 回** (読み出しを待たせない。撮れずに終わった回は諦めた時点で 1 回、合図の後に失敗した回は鳴らし直さない) → 先頭を読む → 作業用 ID 1 を消す → 重複登録の検査を戻す → `VEIN RECORD 1 <offset> <hex>` … `END` → `VEIN KEEP DONE`。撮らなかった・撮れなかったら `VEIN KEEP SKIP <理由>` (`NO_FINGER` = 指が離れていた、ほかは `ERR VEIN` と同じ理由)。**`VEIN IDENTIFIED` の後には必ず `KEEP DONE` か `KEEP SKIP` が 1 行続く**。`VEIN NOMATCH` と `ERR VEIN` の後には何も続かない (外れた回は撮らない。重複登録の検査は戻してある)。指紋互換の層だけの当たりは `VEIN NOMATCH FPHIT=<id> …` で外れと同じ (撮らず、「離して」も鳴らさない)。結果の行を出した後も UART は撮影に使っているので、次の `VEIN` 命令は `KEEP DONE` / `KEEP SKIP` の後に処理される。**照合の直後に乗ったままの指を撮れるかは実機で未確認** (撮れなければ SKIP が続くだけ)。古いファームは `ERR VEIN: IDENTIFY は引数なしか KEEP [ALL] です` を返すので、ホストは `KEEP ALL` に戻す |
| `VEIN VERIFY <id>` | **本番の 1:1 照合** (免許証で本人が決まった後に使う)。`<id>` は 10〜100 (範囲外・数字でないもの・余分な引数は `ERR VEIN: VERIFY の ID は 10〜100 の数字だけです`)。手順は `VEIN IDENTIFY` と同じ (指が置ききるのを待ってから VERIFY `<id>`)。当たれば `VEIN VERIFIED <id>` (`VEIN IDENTIFY` と同じく、点数が読めれば ` SCORE=<点数> TH=<s1> VIA=FV|FP THS=<s0>,<s1>,<s2>` が続く)、不一致 (`01 0C`) は `VEIN NOMATCH` (点数と `VEIN MATCHLOG` の行も `VEIN IDENTIFY` と同じ。指紋互換の層だけで `<id>` に当たった回も `VEIN NOMATCH FPHIT=<id> …`)、ほかは `VEIN IDENTIFY` と同じ。**モジュールの VERIFY は指定外の ID に当たっても成功を返す** (同じ指を 2 つの ID に入れると若い方が返る。引数を仕様の 10 バイトにしても同じ、2026-11-06 実機) ので、当たった ID (`bData[1..5]`) が `<id>` と違えば `VEIN NOMATCH … OTHER=<当たった ID>` を返す |
| `VEIN CANCEL` | **走っている照合を打ち切る** (Refs yhonda-ohishi-alc/alc-app#676。画面が照合を待つのをやめたとき — 例: 静脈の照合中に顔認証で通った — に送る)。対象は `VEIN IDENTIFY` / `VEIN IDENTIFY KEEP [ALL\|LATE]` / `VEIN VERIFY <id>` と `VEIN AUTO` の自動の照合。**読み取りの列に並ばずに即座に効く** (console が共有の印を立て、照合の手順が見る)。指が置ききるのを待つ間 (50ms ごと) と VERIFY を送る直前に見て、立っていればそこで打ち切る。**VERIFY を送った後は止められない** (モジュールに止める命令が無い) ので、モジュールの結果 (指待ち最長 5 秒) を受けてから打ち切る (当たっていても捨てる)。打ち切った照合の応答は、照合中の命令の失敗の行と同じ形で `ERR VEIN CANCELED` (自動の照合は `EVT VEIN AUTO ERR CANCELED`。`VEIN AUTO` の有効/無効は変えない)。`KEEP` 系は失敗と同じ戻し (重複登録の検査を戻す・作業用 ID を消す) を通る。`KEEP LATE` で結果の行を出した後の撮影は打ち切らない。**照合が走っていなければ印を立てずに `VEIN CANCELED IDLE`** を 1 行返す (照合中に送ったときは `VEIN CANCEL` 自身は何も返さない)。引数を付けると `ERR VEIN: CANCEL に引数は要りません`。対応は `DEVICE` の `CAPS=CANCEL` で見分ける |
| `VEIN AUTO ON <秒>` / `VEIN AUTO OFF` | **待機中の自動の照合** (Refs ippoan/alc-app#813)。画面との往復 (`EVT VEIN FINGER` → 画面が `VEIN IDENTIFY`) を挟まないための口。`ON <秒>` (1〜300) で `<秒>` の間だけ有効にし `OK VEIN AUTO ON <秒>`、`OFF` で切って `OK VEIN AUTO OFF` (UART には触れない)。範囲外・形違いは `ERR VEIN: AUTO は ON <1〜300> か OFF です`。有効の間に指の見張りが「無い → 有る」を見たら、`EVT VEIN FINGER` を出した直後に**ファームが自分で素の `VEIN IDENTIFY` と同じ手順** (置ききり待ち・照合・動作記録の読み出し、「離して」の合図も同じ) を走らせ、結果の行を `VEIN ` → `EVT VEIN AUTO ` に置き換えて出す: `EVT VEIN AUTO MATCHLOG …` / `EVT VEIN AUTO IDENTIFIED <id> …` / `EVT VEIN AUTO NOMATCH …` (指紋互換の層だけの当たりは `EVT VEIN AUTO NOMATCH FPHIT=<id> …`)、失敗は `EVT VEIN AUTO ERR <reason>` (`ERR VEIN <reason>` の置き換え)。**書き換えた行は `VEIN IDENTIFIED ` / `VEIN NOMATCH` / `VEIN MATCHLOG` を含まない** (応答を行の中から探す画面が、直後の自分の要求の応答と取り違えないため)。照合の後は今の命令の後と同じく、いったん指が離れるまで次の `EVT VEIN FINGER` は出ない。**OFF に戻る**: 期限切れ・ほかの `VEIN …` 命令 (`CAPTURE` / `FINGER?` / `ENROLL` / `IDENTIFY` / `VERIFY` / `SYNC …` / `SECURITY` / `TEST …`。`AUTO` 自身と、UART に触れない `VEIN SAY` は除く) を受けた・再起動。`KEEP` 系 (記録を出す) は自動では使わない |
| `VEIN SYNC WRITE <id> <offset> <hex>` | **同期の書き込み** (サーバーの記録をモジュールの `<id>` (10〜100) へ書く)。組み立て中のデータへ足す。`<hex>` は 1 行 **192 バイトまで** (384 文字)。`<offset>` は今までに受けたバイト数 (最初は 0 で、0 は組み立てを最初からやり直す)。飛び・重なり・組み立て中の ID が違うときは `ERR VEIN WRITE_SEQ`、合計が 0x2000 バイトを超えると `ERR VEIN WRITE_TOO_BIG` で、どちらも組み立て中のものを捨てる。成功: `VEIN SYNC WRITE <id> <次の offset>`。**ホストは応答を待ってから次の行を送る** (console の 1 行は 512 バイトまで、USB の受信リングは 1024 バイトのため。超えた行は黙って捨てられる)。形の誤り (ID・offset・hex・192 バイト超) は `ERR VEIN: SYNC は …` |
| `VEIN SYNC WRITE <id> END` | 組み立てたデータの先頭が `DE ED DE ED` であることを確かめ (違えば `ERR VEIN WRITE_HEADER`、書かない)、WRITE_ENROLL (`0x23`、§2.2.27) + WRITE_DATA (`0x21`、§2.2.25) で `<id>` へ書く (**フラッシュに書く**。512 バイトずつ、応答が成功でなければ 3 回まで送り直す)。成功: `VEIN SYNC WRITTEN <id> <バイト数>`。組み立て中のものが無い / ID が違えば `ERR VEIN WRITE_SEQ`。END の後、モジュールの動作記録が読めれば結果の行の前に `VEIN WRITELOG <id> <書き込みの塊>` を 1 行出す (無ければ出さない。モジュールに書いた回だけ。成功でも `READ_FAIL` / `RC=…` でも出す。断られた理由 `AES:checksum` / `ret = 3` を残すため、#390) |
| `VEIN SYNC CLEAR <id>` | `<id>` (10〜100) の登録を消す (CLEAR_ENROLL)。成功: `VEIN SYNC CLEARED <id>`、失敗: `ERR VEIN <reason>` (未登録の ID はモジュールの失敗コードがそのまま `RC=…`) |
| `VEIN SYNC INFO` | モジュールの登録人数と上限を読む (GET_ENROLL_INFO、§2.2.18)。成功: `VEIN SYNC INFO USERS=<登録人数> MAX=<上限>` (この機種は上限 100)。ブラウザが「書いたはずの人数」と比べ、モジュールを入れ替えた・初期化した (中身が空になった) ことに気づくのに使う。生体データは含まない |
| `VEIN SYNC WRITE <id> STUDY <offset> <hex>` / `VEIN SYNC WRITE <id> STUDY END` | **記録を覚え込み (学習記録) ごと書き戻す** (ippoan/alc-app#813)。`VEIN SYNC READ <id> STUDY` で読める形 (登録 0x1FA8 + 覚え 0x1FA8、実機 16252 バイト前後) を、`STUDY` 無しの WRITE と同じ手順で組み立てて END で WRITE_ENROLL へそのまま書く (覚えの並べ替え・詰め直しはファームはしない。送る側が済ませる)。違うのは大きさだけ: 合計が **0x4000 (16384) を超える**と `ERR VEIN WRITE_TOO_BIG`、END で **0x3F50 (16208) に足りない**と `ERR VEIN WRITE_TOO_SMALL` (書かない)。先頭の `DE ED DE ED` の確かめ (`WRITE_HEADER`) は同じ。`STUDY` は `<id>` の直後に置き、塊と END で揃える (途中で有無が変わる・END だけ違うと `ERR VEIN WRITE_SEQ`。offset 0 は有無に関わらず最初からやり直す)。応答は `STUDY` 無しと同じ (`VEIN SYNC WRITE <id> <次の offset>` / `VEIN SYNC WRITTEN <id> <バイト数>`)。1 行 192 バイトの上限も同じ。**この口を知らない古いファームは `ERR VEIN: SYNC は …` を返す**ので、画面はそれで有無を見分ける。`STUDY` 無しの WRITE は今までどおり 0x2000 まで |
| `VEIN SYNC READ <id> STUDY` | **記録を覚え込み (学習記録) ごと読む** (ippoan/alc-app#817)。モジュールは照合で当たるたびに、当たった枠の覚えに撮影を足す (最大 6 件)。`<id>` (10〜100) の記録を READ_ENROLL (`0x22`) を **len 6・data = ID (u32 LE) + `0x99` + `0`** で送って読む (PC 用 DLL の `FV_ReadDevTemp(h, id, "STUDY")` と同じ)。応答の大きさは **`bData[1..5]` の u32 LE** (素の READ_ENROLL は 2 バイト) で、覚えがある枠は 16252 バイト、無い枠は 8156 バイト (2026-12-07 実機)。続けて READ_DATA 種別 `0x22` で読み、成功: `VEIN ENROLL` と同じ `VEIN RECORD <id> <offset> <hex>` … `VEIN RECORD <id> END <総バイト数>`。大きさが 0 か **0x4000 (16384) を超える**と `ERR VEIN READ_FAIL`、未登録などモジュールの失敗は `ERR VEIN RC=…`。書き換えはしない。`STUDY` 以外・ID の範囲外・余分な引数は `ERR VEIN: SYNC は …`。**この口を知らない古いファームも同じ `ERR VEIN: SYNC は …` を返す**ので、画面はそれで有無を見分ける (能力の名乗りは無い) |
| `VEIN SECURITY [<0-2>]` | **照合の厳しさ (安全レベル)**。引数なしは読む (GET_SYSTEM_INFO `0x03` の `bData[5]`、§2.2.3)、`0`〜`2` は書いてから読み直す (XG_CMD_SET_SECURITYLEVEL `0x07`、§2.2.7)。成功: `VEIN SECURITY <レベル>`。0 が最も緩く (本人を落とす率 0.001%・他人を通す率 0.001%)、2 が最も厳しい (0.05%・0.0001%)。動作記録の `th[s0, s1, s2]` はレベル 0〜2 の閾値と見られる (実機の合否が s1 と合う = 工場の既定は 1)。`01 10` は `ERR VEIN UNSUPPORTED`、ほかの失敗は `ERR VEIN <reason>`。3 以上・数字でないもの・余分な引数は `ERR VEIN: SECURITY は引数なし (読む) か 0〜2 です`。生体データは含まない |
| `VEIN TEST ENROLL <id>` | **試験用**。モジュール自身の登録に ID `<id>` (**2〜9 だけ**。1 は読み取りの作業用で毎回消されるので不可。範囲外・数字でないものは `ERR VEIN: TEST の ID は 2〜9 の数字だけです`) で 1 回登録する: ID を CLEAR → ENROLL (読み取りと同じ引数) で止め、READ_ENROLL も削除もしない (モジュールに残る)。成功: `VEIN TEST ENROLLED <id>`、失敗: `ERR VEIN <reason>`。指を待つので最大 15 秒強 |
| `VEIN TEST VERIFY <id>` | **試験用**。モジュール自身の照合 (`0x17` VERIFY) を ID 指定で 1 回行う。**`<id>` は 0 か 2〜9 か本番の 10〜100 (VERIFY だけ 0 と 10〜100 を許す — 照合は読むだけで登録を書き換えないので、同期で書いた記録を 1:1 で試せる。範囲外・数字でないものは `ERR VEIN: VERIFY の ID は 0 か 2〜100 の数字だけです`)。0 以外は 1:1、`0` は 1:N (登録済み全員から探す、§2.2.21)。1:N の成功時は `DATA` の先頭 4 バイト (LE) が当たった ID**。指を待つ途中経過 (置いて・離して) は読み取りと同じに扱う。最終応答: `VEIN TEST VERIFY <id> RC=<応答データの 1 バイト目、16 進 2 桁> DATA=<残りの 16 進>` (`DATA` は先頭 32 バイト = 64 文字で切る)。`01 10` (非対応) は `ERR VEIN UNSUPPORTED`、他は `ERR VEIN <reason>`。**引数の並び (`bData[0..4]` = ID LE) と応答の形は推測 — 実機で確認**。VERIFY が指を待たず即座に「指が無い」系を返す機種かどうかも**実機で確認** (そうなら FINGER_STATE で指を待ってから送る形に直す) |
| `VEIN TEST IMAGE` | **試験用**。撮影して生画像を読む: READ_IMAGE (`0x24`、送る `bData` は 6 バイトの 0) で撮影し、応答の `bData[1..3]` = 幅・`[3..5]` = 高さ (LE) を受けて、READ_DATA の種別 `0x24` で幅 × 高さバイト (8bit グレースケール、320×240 なら 76,800 バイト) を 512 バイトずつ読む。指を待つ途中経過 (置いて・離して・撮り直し) は登録と同じに扱う。成功: 画素を 1024 バイトずつ `VEIN TEST IMAGE <offset> <大文字 16 進>` で出し (320×240 なら 75 行)、最後に `VEIN TEST IMAGE END <幅> <高さ> <総バイト数>`。**行は読み終えてから続けて出す** (57600 bps で読み出しに 15 秒ほど)。`01 10` (非対応) は `ERR VEIN UNSUPPORTED`、他は `ERR VEIN <reason>`。引数を付けると `ERR VEIN: IMAGE に引数は要りません`。**生体データ (指の画像) そのもの** — 個体ごとの写り方の違いを目で比べるためだけの口で、運用の画面からは送らない。**`0x24` は仕様書の表に無く、DLL の解析からの推測。この機種の実機で通るかは未確認** (ippoan/alc-app#436) |
| `VEIN TEST DEBUG` | **試験用**。接続してモジュールの動作記録 (GET_DEBUG `0x26` → READ_DATA 種別 `0x26`、4096 バイトの文字) を読み、**そのまま行ごとに** `VEIN TEST DEBUG <行>` で返し、最後に `VEIN TEST DEBUG END <行数>`。NUL は落とし、空行は飛ばし、1 行は 200 文字で切る。照合 (`VEIN IDENTIFY` / `VEIN VERIFY`) の点数 (`SCORE=`) をどの行から取っているかを実機の行で確かめるための口。送るのは接続と GET_DEBUG/READ_DATA だけ。引数を付けると `ERR VEIN: DEBUG に引数は要りません`。失敗は `ERR VEIN <reason>` |
| `VEIN TEST READ <id>` | **試験用**。`<id>` は 2〜100 (それ以外・余分な引数は `ERR VEIN: READ の ID は 2〜100 の数字だけです`)。接続して ID の登録データ (READ_ENROLL → READ_DATA。`VEIN ENROLL` の読み出しと同じ) をそのまま読み、`VEIN ENROLL` と同じ `VEIN RECORD <id> <offset> <HEX>` 行と `VEIN RECORD <id> END <総バイト数>` で返す。照合を重ねるとモジュールが記録 (学習記録を含む) を書き換えるかを、前後で読み比べて確かめるための口。書き換えはしない。未登録・失敗は `ERR VEIN <reason>` |
| `VEIN TEST SYSINFO` | **試験用**。モジュールの設定を GET_SYSTEM_INFO (`0x03`、送る `bData` 無し) で読み、応答のデータ部をそのまま返す。成功: `VEIN TEST SYSINFO RC=<1 バイト目、16 進 2 桁> DATA=<残り 15 バイトの 16 進>` (失敗コードも解釈せずにこの形で返す)。`01 10` (非対応) は `ERR VEIN UNSUPPORTED`、他は `ERR VEIN <reason>`。引数を付けると `ERR VEIN: SYSINFO に引数は要りません`。生体データは含まない。**番号と応答の並びは推測** — 照合の厳しさ (安全レベル) が個体で違うかを比べるために、データ部を実機で読む (ippoan/alc-app#436) |
| `VEIN TEST RAW <待ち ms> <16 進>` | **試験用**。16 進のバイト列 (1〜192 バイト) を**枠も和も付けずにそのまま** UART へ送り、返ってきたバイトをそのまま返す。接続 (CONNECTION) もしないので、送る側が XG の 24 バイト枠や指紋互換の `EF 01` 枠を組み立てる。最初の 1 バイトを `<待ち ms>` (0〜30000) まで待ち、その後はバイトの間が空くか 1024 バイトたまるまで読む。成功: `VEIN TEST RAW RX=<大文字 16 進>` (何も返らなければ `RX=` のまま)。形が違えば `ERR VEIN: RAW <待ち ms (0〜30000)> <16 進 (1〜192 バイト)> です`。仕様書に節の無い命令 (`GET_DEBUG 0x26`・`WRITE_IMAGE 0x25`・指紋互換の `EF 01` 形式) が通じるかを確かめるための口で、`VEIN TEST RAWQ` でためた分があれば**その後ろにつないで 1 回で流す** (送ったら空になる)。運用の画面からは送らない。**モジュールに何でも送れる** — 登録の消去や設定の書き換えも通るので、試験台の個体にだけ使う (ippoan/alc-app#436) |
| `VEIN TEST RAWQ <16 進>` | **試験用**。16 進のバイト列 (1〜192 バイト) を**送らずに端末の中にためる**。成功: `VEIN TEST RAWQ <ためたバイト数>`。合わせて 4096 バイトを超えたら全部捨てて `ERR VEIN: RAWQ は合わせて 4096 バイトまでです (ためた分は捨てた)`。形が違えば `ERR VEIN: RAWQ <16 進 (1〜192 バイト)> です`。UART には触れない。次の `VEIN TEST RAW` が、ためた分の後ろに自分の分をつないで流す。**1 行 = 1 枠のまま持ち**、`VEIN TEST RAWGAP` で決めた間隔を枠の間に置く。指紋互換の DownChar (`EF 01` の `0x09`) はモジュールが命令の直後にデータが続くのを待ち、間が空くと受信を打ち切る (`SynoRevDataEndPkt TIMEOUT`) — コンソールの 1 行 (512 文字) には 1 人分 (700〜850 バイト) が載らないので、ためてからまとめて流す (ippoan/alc-app#436) |
| `VEIN TEST RAWGAP <ms>` | **試験用**。次からの `VEIN TEST RAW` で、ためた枠 (`VEIN TEST RAWQ` の 1 行) の間に置く間隔を 0〜1000 ms で決める (起動時は 0 = 詰めて流す)。成功: `VEIN TEST RAWGAP <ms>`。形が違えば `ERR VEIN: RAWGAP <ms (0〜1000)> です`。UART には触れない。間隔は枠を UART の送信バッファに渡した時点から数える (57600bps で 1 バイト約 0.17 ms の送出時間を含む)。指紋互換の DownChar は、枠を詰めて流すと 1 枠ずつ取りこぼし、間が空きすぎると打ち切る — 通る間隔を探すための口 (ippoan/alc-app#436) |
| `VEIN TEST BAUD <0〜4>` | **試験用**。モジュールの UART の速度を番号 (0=9600 1=19200 2=38400 3=57600 4=115200) で書き (SET_BAUDRATE `0x06`、§2.2.6)、端末の側も同じ速度に切り替えて接続し直す。成功: `VEIN TEST BAUD OK BAUD=<bps>`。新しい速度で答えなければ端末の側を元に戻し、速度を探し直して `ERR VEIN <reason>`。形が違えば `ERR VEIN: BAUD <0〜4> です (…)`。**モジュールは速度を電源を切っても覚えている** (2026-11-04 実機)。端末は起動時に速度を探し (115200 → 57600 → 38400 …)、115200 でなければ 115200 に切り替える (`EVT VEIN BAUD 115200 FROM <bps>`。切り替えられなければ `EVT VEIN BAUD <bps> KEPT <reason>`)。8 KB の記録の読み出しは 57600 で 2.3 秒、115200 で 1.5 秒。**115200 にした機体に、この切り替えを持たない古いファームを入れると指静脈と話せない** (新しいファームに戻せば直る) |
| `VEIN TEST CAPACITY` | **試験用**。登録ユーザー数と登録できる上限を GET_ENROLL_INFO (`0x14`、§2.2.18、送る `bData` 無し) で読む。成功: `VEIN TEST CAPACITY USERS=<bData[1..5] LE> MAX=<bData[9..13] LE>`、失敗: `ERR VEIN <reason>`。引数を付けると `ERR VEIN: CAPACITY に引数は要りません`。生体データは含まない。**応答の読み方は仕様書どおりで、WS-FVS10 の実機では未確認** |
| `VEIN TEST CLEAR <id>` | **試験用**。ID `<id>` の登録を消す (CLEAR_ENROLL)。成功: `VEIN TEST CLEARED <id>`、失敗: `ERR VEIN <reason>` (未登録の ID はモジュールの失敗コードがそのまま `RC=…` で返る) |
| `HCE VALUE <16 桁> <1〜300>` | **携帯 (HCE) への問いに使う値** (`vein-gps`・`timecard-c6`・`alarm`、ippoan/alc-app#1250。`DEVICE` の `CAPS` に `HCE` がある機体にだけ送る)。値は小文字の 16 進ちょうど 16 桁、2 つ目は残り秒。成功: `OK HCE VALUE`、桁・大文字・秒の範囲が違えば `ERR HCE VALUE` (どちらも中身を載せない)。RAM だけに持ち、残り秒を過ぎるか再起動で消える。送り直すと置き換わる。**値を持つ間だけ**、携帯らしい応答 (Type-B が免許証以外・FeliCa・Type-A の乱数 UID) があった周に ISO-DEP で 2 往復する。1 回置くごとに 1 回だけで、失敗しても打ち直さず何も出さない (応答が 1 秒途切れたら次の 1 回)。答えは下の `EVT PHONE` |

**ID の分け方** (モジュールの上限は 100 人): **1** = 読み取り (`VEIN CAPTURE`) の作業用 / **2〜9** = 試験 (`VEIN TEST ENROLL\|VERIFY\|CLEAR`) / **10〜100** = 本番 (`VEIN ENROLL` / `VEIN SYNC …`)。確認タブの試験が本番の登録を上書きしないよう重ねない。`VEIN IDENTIFY` (VERIFY 0) は ID を取らず、登録済み全員から探す。

**`VEIN TEST` の INFO / COPY / WRITE / REBUILD は ippoan/alc-app#436 の切り分けが済んだので外した** (0.1.6)。WRITE は本番の口 `VEIN SYNC WRITE` として残る。

- **生体データ (記録・特徴量) を出すのは `VEIN RECORD` 行 (と旧経路の `VEIN CHARA` 行) だけ**: 受け取った `SYNC WRITE` の hex・読んだ記録は `ERR` の行・crash_log・リング・EVT・PWALOG・ログのいずれにも書かない (エラー文は理由だけで受け取った語を含めない。コマンドの `Debug` は大きさだけ)
- 引数の並びは Waveshare の公開仕様 Ver 2.3 のとおり (READ_ENROLL / VERIFY / CLEAR は `bData[0..4]` = ID LE、WRITE_ENROLL は ID LE + 大きさ LE の 8 バイト、WRITE_DATA は種別 + オフセット + 大きさの 9 バイト + 本体 + 本体の和)。VERIFY (1:1・1:N) は 0.1.5 の実機で確認済み。**推測・実機で確認**: WRITE_DATA の「種別」に WRITE_ENROLL の `0x23` を入れること (仕様の表に従ったが、本文の備考は READ_ENROLL のまま)、WRITE_DATA 1 塊の応答が 24 バイトのパケットで来ること、書き込みに `data_ms` (1 秒) で足りること、書き戻した記録が VERIFY で当たること

試験用のコマンドは**モジュール自身の登録と照合で撮像を確かめる診断**で、運用の画面からは送らない。開発用の端末の画面の `window.alcVein` からだけ送る (機体の撮像・モジュールの照合の確かめは別の機体・別の指でも今後要るため、口は残す)。指の見張りと同じ UART なので、同じ読み取りスレッドの列で直列に処理する。

`<reason>`: `NO_MODULE` (接続に応答なし) / `TIMEOUT` (途中で応答が途絶えた・`VEIN ENROLL` で指が 10 秒離れない) /
`NO_FINGER` (指が置かれずモジュールが待ちを打ち切った) / `READ_FAIL` (応答の破損・
読み直しの上限・登録データから特徴量 1 件を取り出せない) / `RC=<hex 2 桁>` (モジュールのエラーコード) / `UNSUPPORTED` (VERIFY・指の状態がコマンド非対応 `01 10`) / `RETAKE` (`VEIN ENROLL` の置き直し照合が外れた。登録は消してある) / `WRITE_SEQ`・`WRITE_TOO_BIG`・`WRITE_TOO_SMALL`・`WRITE_HEADER` (`VEIN SYNC WRITE` の組み立ての誤り。`WRITE_TOO_SMALL` は STUDY の END だけ)。`VEIN CAPTURE` は
指を待つので**応答まで最大 15 秒強かかる** (途中経過 1 つにつき 15 秒)。続けて
送った分は順に処理する。`VEIN SAY` は読み取り中でもすぐ鳴る。

**携帯の答え** (ippoan/alc-app#1250): `EVT PHONE <50 桁>`。小文字の 16 進を 1 続きで、値 16 桁 + 状態 2 桁 +
端末が毎回作る乱数 8 桁 + 署名 24 桁。端末は署名を確かめない (検算はサーバー)。同じかざしで読めた FeliCa の
`EVT TIMECARD` より先に出る (値を受け取る前から載っていた携帯は除く)。この行はリング・遠隔ログには残さない。

**指の見張り** (Refs ippoan/alc-app#436): `vein` build は依頼 (`VEIN CAPTURE` / `VEIN FINGER?`) の無い間、
100ms ごとにモジュールへ指の有無を問い合わせ、**「無い → 有る」に変わったときだけ**
`EVT VEIN FINGER` を 1 行出す (画面はこれを受けて照合 = `VEIN CAPTURE` を始める。ファームは撮らない。ただし `VEIN AUTO ON <秒>` で有効にした間は、続けてファームが素の照合を走らせ `EVT VEIN AUTO …` を出す — 上の `VEIN AUTO`)。

| 行 | 意味 |
|---|---|
| `EVT VEIN FINGER` | 指が置かれた。指が離れる (「無い」を見る) まで次は出ない。`VEIN CAPTURE` の後も、いったん「無い」を見るまで出ない。起動時から置かれている指でも出ない |
| `EVT VEIN AGAIN <理由>` | 読み取り・照合・登録の途中で撮れなかった (モジュールが撮り直しを求めた)。`<理由>` はモジュールの失敗コードの大文字 16 進 2 桁 (`11` = 静脈が写らない・`09` = 同じ指でない)。同時に端末が案内を 1 回鳴らす (`11` は「配置を確認してください」、`09` は「指を離して、置き直してください」)。**端末は撮り直しを待たない** (2026-12-13、Refs #390。1 回置いただけで撮り直しの案内が十数回鳴った): 1 回の命令で `AGAIN` は多くて 1 回で、その命令は `ERR VEIN RC=<理由>` で終わる。モジュールには止める命令が無く撮り直しを続けるので、端末は残りの応答を黙って読み捨て (音も `EVT` も出さない。1 つの応答を待つのは指待ちと同じ最長 15 秒、指が離れればモジュールの指待ちの時間切れ (約 5 秒) で終わる)、モジュールが終わってから `ERR` の行を出す。撮り直しの前にモジュールが送る「離して」(`0x21` の 1 ms 後に `01 11`) は撮れた合図ではないので、鳴らさず `EVT VEIN RELEASE` も出さない。生体データは含まない |
| `EVT VEIN RELEASE` | 端末が「離して」の合図 (ビープ + 「指を離してください」) を鳴らした (撮れた回だけ。モジュールの「離して」の直後 200ms 以内に撮り直しが来た回は鳴らさず出さない)。読み取り・照合・登録・`VEIN IDENTIFY KEEP LATE` の後ろの撮影など、合図を鳴らすすべての経路で 1 回ずつ出る。照合の結果の行からピまでの時間を測るのに使う。生体データは含まない |
| `EVT VEIN PLACE <回目> <合計>` | `VEIN ENROLL` の途中で置き直してもらうとき。`<合計>` は置く回数の合計 (= 撮影の本数 4。登録の後の確認の照合はしない)。`<回目>` は撮影の 2〜4 枚目で、モジュールが次の指を待ち始めたときに出す (撮れた直後に決め打ちで鳴らすと早すぎる)。同時に端末が「もう一度置いてください」を鳴らす。生体データは含まない |
| `EVT VEIN FINGER UNSUPPORTED` | モジュールが指の状態コマンドに `01 10` (コマンド非対応) を返した。**見張りをやめる** (再起動まで出ない)。1 回だけ出る |

- 非対応と決めるのは `01 10` だけ。時間切れ・壊れた応答・他のエラーコード・想定外のデータは一時的な失敗として
  見張りを続ける (連続 3 回失敗したら間隔を 5 秒に延ばし、成功したら 100ms に戻す。`EVT` は出さない)
- 接続 (CONNECTION) は見張りを始めるとき・失敗の後・`VEIN CAPTURE` の後だけ送り、問い合わせのたびには送らない
- 読み取り中は問い合わせない (UART に触るのは vein スレッド 1 本で、直列)
- **コマンド番号と応答の読み方は推測**: 指の状態コマンドを XG 系の `0x10` とし、成功 (`bData[0]` = 0) の
  `bData[1]` が 1 なら有る・0 なら無いと読む。仕様書 (Communication Protocol Ver 2.3) の本文が repo に無く、
  WS-FVS10 で通るかは未確認。`VEIN FINGER?` を打って確かめる (`UNSUPPORTED` ならこの機種では見張れない。
  `RC=` や `READ_FAIL` なら番号か読み方が違う)

上記に無いコマンド、または対応しない機種向けのコマンドは
`ERR UNSUPPORTED (<kind>)` を返す (`<kind>` は §2 の語彙。現場の切り分け用)。
機種固有コマンド (`QR` / `MEASURE` / `PRINT` / `OTA` 等) は各機種のドキュメントを参照:

- CoreS3: [`crates/hub-drivers/src/host_link.rs`](../crates/hub-drivers/src/host_link.rs) の doc
- 印刷ブリッジ: [`crates/atoms3-print/src/console.rs`](../crates/atoms3-print/src/console.rs) の doc
- タイムカード端末: [`crates/atoms3-timecard/src/console.rs`](../crates/atoms3-timecard/src/console.rs) の doc
- 警告デバイス: [`crates/atoms3-alarm/src/console.rs`](../crates/atoms3-alarm/src/console.rs) の doc
- 測定台 (`bp-station`): `OTA` / `OTA SERIAL` を含め機種固有コマンドを持たない (共通実装のみ)

`OTA SERIAL` / `OTA CONFIRM` (§6) に答えるのは `timecard` と `cores3`
(Refs ippoan/alc-app#403) と `alarm` (Refs ippoan/alc-app#425) だけ。他の機種は
`ERR UNSUPPORTED (<kind>)` を返す
(`OTA ` で始まらないので、§6 のホストは応答が無いまま時間切れで諦める)。
**この対応より前の版の CoreS3 も `ERR UNSUPPORTED (cores3)` を返す** — その機は
一度 web インストーラか `OTA <url>` / WS の `ota` で上げてからでないと、§6 では
更新できない。**この対応より前の版の警告デバイスも `ERR UNSUPPORTED (alarm)` を返す** —
ネットワークを持たないので、一度 web インストーラ (docs/alarm.html) で焼き直してから
でないと、§6 では更新できない。

## 5. どこに実装が在るか

| | ファイル |
|---|---|
| 行解析 (純粋・テスト済み) | [`crates/hub-core/src/protocol.rs`](../crates/hub-core/src/protocol.rs) |
| 共通実装 (`handle_common` / `handle_ota_serial` / `feed_serial_ota` / `handle_omron` / `handle_pair` / `handle_wifi_cfg` / `start_common`) | [`crates/hub-drivers/src/console.rs`](../crates/hub-drivers/src/console.rs) |
| シリアル OTA の書き込み・確定・戻し (§6) | [`crates/hub-drivers/src/ota.rs`](../crates/hub-drivers/src/ota.rs) |
| 機種の語彙 (`HostKind`: label / `AUTH TICKET` 可否 / `BOARD=` 要否) | [`crates/hub-core/src/protocol.rs`](../crates/hub-core/src/protocol.rs) の `HostKind` |
| CoreS3 固有分 | [`crates/hub-drivers/src/host_link.rs`](../crates/hub-drivers/src/host_link.rs) |
| 印刷ブリッジ固有分 | [`crates/atoms3-print/src/console.rs`](../crates/atoms3-print/src/console.rs) |
| タイムカード端末固有分 | [`crates/atoms3-timecard/src/console.rs`](../crates/atoms3-timecard/src/console.rs) |
| 環境センサー端末固有分 | [`crates/atoms3-env/src/console.rs`](../crates/atoms3-env/src/console.rs) |
| 警告デバイス固有分 | [`crates/atoms3-alarm/src/console.rs`](../crates/atoms3-alarm/src/console.rs) |
| 測定台 (`bp-station`) | 固有分は無し — `start_common` をそのまま呼ぶ (`crates/atoms3-nfc/src/main.rs`) |

**新しい機種のコンソールを丸写しで作らないこと** — とくに `AUTH SET`
(device credential を NVS へ書く口) や `OMRON BP` の応答文言を機種ごとに
増やすと、provisioning や `/device/setup` の挙動が機種ごとに割れる。

## 6. シリアル OTA (`OTA SERIAL` / `OTA CONFIRM`)

LAN も Wi-Fi も無い `timecard-station` と、キオスクの PC に USB でつながる CoreS3
(`cores3` / `cores3-wifi` / `cores3-dev`、Refs ippoan/alc-app#403)、運行管理者の PC に
USB でつながる警告デバイス (`alarm`、Refs ippoan/alc-app#425) を、その PC の
ブラウザ (キオスク PWA、`ippoan/alc-app` の `web/`) から更新する口 (Refs #279)。
ブラウザが Pages (`https://ippoan.github.io/alc-app-s3/…`) から取った app 単体
イメージを Web Serial で**動作中の app** に流し込み、app が裏スロットへ書いて
再起動する。bootloader には入れないので NVS (登録・設定) は残る。

ホスト → 端末の行は `\n` で終わり、端末 → ホストの行は CRLF で終わる。
`EVT …` やログの行が間に混ざるので、**ホストは `OTA ` で始まる行だけを見る**。

0. ホスト: **書き込みを始める前に** `OTA CONFIRM` を送り、応答
   `OTA CONFIRMED RX=<受信リングのバイト数>` (例 `OTA CONFIRMED RX=8192`) の `RX=` を読む。
   `RX=` は機種ごとで、端末が実際に取れた大きさを名乗る。シリアル OTA を受ける機種
   (CoreS3 / `timecard` / `alarm`) は 8192 (確保に失敗した機は 1024 に落ちて、そう名乗る)
   - **`RX=` がチャンク長 (4096) 以上のときだけ `OTA SERIAL` を送る**
   - `RX=` が無い (`OTA CONFIRMED` だけを返す古い版) か、チャンク長より小さい機には
     `OTA SERIAL` を送らない。配布ページ (web インストーラ) から書き直す。
     受信リングが満杯のとき、端末は受けたバイトを捨てる (ホストへ待てとは伝わらない)
     ので、チャンクが揃わず `OTA ERR timeout` になる。小分けにして間を置いても
     落ちることがあり、時間も掛かりすぎる
   - `OTA CONFIRM` は確定待ちの機では確定もする (8.)。確定待ちでなければ何も変えない。
     **ホストは `DEVICE` で FLAVOR を確かめた後に探りを送る** (確定の条件 7. と同じ)
1. ホスト: `OTA SERIAL <size> <flavor>` — `<size>` はイメージのバイト数 (10 進)、
   `<flavor>` は §2 の語
2. 端末: 受け入れたら `OTA READY 4096 RX=<受信リングのバイト数>` (例 `OTA READY 4096 RX=8192`。
   最初の数字はチャンク長、`RX=` は 0. と同じ値)。`RX=` の無い `OTA READY 4096` を返す
   古い版も在る。断るときは `OTA ERR <reason>`:

   | `<reason>` | 意味 |
   |---|---|
   | `flavor` | 自分のビルドと flavor が違う |
   | `size` | 256 KiB (`MIN_IMAGE_BYTES`) 未満か、次のスロット長を超える |
   | `busy` | 別の OTA (HTTP 版の `OTA <url>` / WS の `ota` を含む) が走っている。**CoreS3 は点呼中もこれで断る** (書き込みは始めない。点呼が終わってから送り直す) |
   | `begin` | `esp_ota_begin` に失敗した |

3. ホスト: 生のバイト列を 4096 B ずつ送る (最後は端数)。**`OTA ACK` を受けてから
   次を送る** (stop-and-wait)
   - チャンクは 1 回の書き込みで送ってよい (0. で `RX=` がチャンク長以上と確かめてある)
4. 端末: 1 チャンクを flash に書くたびに `OTA ACK <累計バイト数>`
   - 書き込みに失敗したら `OTA ERR write`
   - 10 秒バイトが来なければ `OTA ERR timeout`
   - どちらもスロットは切り替えず、行モードへ戻る (続けて次の `OTA SERIAL` を送ってよい)
5. 端末: `size` バイトを受け切ったら esp_image を検証する
   - 成功: NVS に「確定待ち」の印を立て、`OTA OK` を返し、約 500 ms 後に再起動する
   - 失敗: `OTA ERR verify` (スロットは切り替えない)
6. 再起動後: ホストは再接続して `DEVICE` を送る → `DEVICE timecard VER=<ver> FLAVOR=timecard-station`
   (CoreS3 は `DEVICE cores3 VER=<ver> BOARD=<board> FLAVOR=cores3` — `FLAVOR=` は `KEY=` で拾う。
   警告デバイスは `DEVICE alarm VER=<ver> FLAVOR=alarm`)
7. ホスト: FLAVOR が期待どおりなら `OTA CONFIRM` を送る
8. 端末: 確定待ちなら確定して印を消し、`OTA CONFIRMED RX=<受信リングのバイト数>` を返す
   (ホストは `OTA CONFIRMED` で始まる行として待つ。`RX=` の無い古い版も在る)
   - 確定待ちでなくても同じ行を返す (冪等)
   - 印があるのに起動から 10 分 (`OTA_VERIFY_TIMEOUT_MS`) 以内に `OTA CONFIRM` が
     来なければ、前の image へ戻す。戻った先の起動で
     `EVT OTA_ROLLED_BACK … reason=serial_unconfirmed` が出る
   - 起動時に確定待ちなら `EVT OTA_SERIAL_PENDING slot=<label> timeout_ms=600000` が出る

- 版 (`VER`) の一致は「更新するか」の判定にだけ使う。確定の条件にはしない
- 印の無い未確定 (web インストーラ / `espflash` で入れた機) には何もしない
- `READY` の後のバイトは行に分けずに受けるので、途中に `\r` / `\n` があってもよい
  (受信は #277 で無変換)。CoreS3 は受信中だけ Improv フレームの振り分けも止める
  (イメージの中身が IMPROV マジックに当たりうる)。受け切る・`OTA ERR write|timeout|verify`
  のどれで終わっても、次のバイトから行と Improv の振り分けに戻る
- **受信中はホストが他の行を送れない** (`HB OK` も生バイトとして読まれる)。CoreS3 の
  沈黙警告は heartbeat が 10 秒途切れると鳴るので、ホストは `OTA SERIAL` の前に
  `HB OFF` で監視を止める (または `HB OK grace=<秒>` で締切を延ばす) こと
- **警告デバイス (`alarm`) と、警告デバイスを兼ねる Vein Base (`timecard` の `vein` build) も同じ**: ホストは `OTA SERIAL` の前に heartbeat の見張りを
  休ませる (`HB OFF` か `HB OK grace=<秒>`)。休ませないと、受信中は `HB OK` が届かず
  10 秒でブザーが鳴る。警告デバイスは `ws_uplink` を持たないので、確定の口は
  `OTA CONFIRM` だけ (来なければ 10 分で前の image へ戻る)
- WS の常時接続 (`ws_uplink`) も、繋がった時点 (未登録の機は起動直後) で image を
  確定する (Refs #217)。LAN / Wi-Fi のある CoreS3 では `OTA CONFIRM` より先にそちらで
  確定することがあるが、そのあとの `OTA CONFIRM` にも `OTA CONFIRMED` を返す (冪等)
- ホストは FLAVOR に対応する bin を送る (機体は flavor が自分と完全一致しなければ
  `OTA ERR flavor` で断る)。Pages の app 単体イメージ: `cores3` =
  `firmware/alc-hub-cores3-app.bin`、`cores3-wifi` = `firmware/alc-hub-cores3-wifi-app.bin`、
  `cores3-dev` = `firmware/alc-hub-cores3-dev-app.bin`、`timecard-station` =
  `firmware/alc-hub-atoms3-timecard-station-app.bin`、`alarm` =
  `firmware/alc-hub-atoms3-alarm-app.bin`。版は同じ階層の manifest
  (`manifest.json` / `manifest-wifi.json` / `manifest-timecard-station.json` /
  `manifest-alarm.json`) の `version`

**既知の限界**: 新しい app が起動直後に落ちる (確定の口までたどり着かない) と戻らない —
web インストーラの bootloader (espflash 同梱の `boot.bin`) は rollback を持たず、
確定も戻しも app が行うため。USB はつながっているので、web インストーラで焼き直して
復旧する。
