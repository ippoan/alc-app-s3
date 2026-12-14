# alc-fp001s-rp2354

FP001S(Grow の顔・手のひら静脈モジュール)端末のファーム。RP2354A(ippoan/vein-base の `pcb/fp001s_test_board` t3)か、同じ配線の Raspberry Pi Pico 2 で動く。

- USB は CDC 2 本(composite): **1 本目 = コンソール**(`docs/console-protocol.md`。`PING` / `DEVICE` / `AUTH KEYGEN [FORCE]` / `AUTH PUBKEY` / `AUTH SIGN <nonce>` / `OTA SERIAL <size> fp001s` / `OTA CONFIRM`)、**2 本目 = FP001S の UART そのまま**(115200 8N1、`EF AA` のフレームを両方向に素通し)。
- UART0: GP0 TX → FP001S の RXD(黄)、GP1 RX ← TXD(黒)。
- FP008(命令は同じ EF AA)も同じファームで動く(2026-11-26 に Pico 2 で顔・手のひらの登録と照合を確認)。FP008 の赤外線近接センサー(マニュアル 7 章、8 ピンのコネクタ脇の 4 パッド 1 VCC 3.3V / 2 TX / 3 RX / 4 GND、9600 8N1)の TX を **GP5(UART1 RX)**へ、モジュールの IRQ(コネクタ 5 番)を **GP2** へ。コンソールの `IR` が最新の心拍(赤外線の値・しきい値・電流)と IRQ を返す(`docs/console-protocol.md` §2 の表)。パッドの VCC はつながない(センサーはコネクタ 6 番から給電)。本番の基板(vein-base の `pcb/fp008_board` f12)は GP2 だけで、パッドは引いていない。
- 人感で照合を始める: GP2 は内部プルアップ。起動後に一度でも 0 を見たら FP008(`DEVICE` の `BOARD=fp008`)、見ていなければ FP001S(IRQ の線が無くピンは 1 のまま、`BOARD=fp001s`)。FP008 では IRQ が 0 → 1 になったとき、ホストが 20 秒以内に何も送っておらず、前の照合も済んでいれば、ファームが自分で照合(MID_VERIFY、10 秒)を送る。コンソールに `EVT PRESENCE 1|0`・`EVT VERIFY START TIMEOUT_S=10`・`EVT VERIFY OK ID=<id> NAME=<名前>` / `EVT VERIFY NG RESULT=<n>` が出る。モジュールの返事はインターフェース 1 にもそのまま流れる(ホストが読んでいなければ 50 ms で捨てる)。人感は当てにならないことがある(2026-11-26〜27 の試験で、人がいても 0 のまま・1 のままの回があった)
- 表示灯(FP008 だけ。FP008 の MID_LED 0x90 は 0 = 緑・1 = 赤・2 = 青、マニュアルの「白」は FP008 では青): 人がいなくて何も動いていない(ファームの照合が無く、ホストが 20 秒 UART に書いていない)間は青をゆっくり暗く点滅(2 秒点灯・2 秒消灯)。モジュールに明るさの命令は無いので、点灯と消灯を続けて送る最短の光を 30 ms ごとに出して暗くする(2026-12-14 に基板で目で見て決めた。35 ms はちらつく)。人感で緑を点け、人感で始めた照合が OK なら赤を 2 回点滅(0.25 秒)、まだ人がいれば緑に戻す。ファームの LED の命令への返事はインターフェース 1 に流さない(`proto::LedReplyDrop`)。
- 鍵は VoiceS3R(`alarm`)と同じ: `AUTH KEYGEN` で機体が ed25519 の鍵対を作り、seed はフラッシュの最後の 4 KiB に置く(外へは出さない)。応答の形は `alc_hub_core::alarm_key` と 1 文字も違わない(no_std の写し、`src/proto.rs`)。Secure Boot と OTP は使わない(取り消せない操作は無い)。
- シリアル OTA は §6 と同じ行(`OTA READY 4096 RX=4096` → 4096 B ずつ `OTA ACK <累計>` → `OTA OK`)。書き先は動いていない方の区画(A / B、`partition_table.json`)。イメージは「試してから確定」(TBYB): 再起動後に `OTA CONFIRM` が来れば ROM の `explicit_buy` で確定、10 分来なければウォッチドッグを止めて ROM に前の区画へ戻させ、戻った側が `EVT OTA_ROLLED_BACK slot=<A|B> reason=serial_unconfirmed` を出す。起動直後に落ちるイメージも同じく戻る(ESP の機種の「既知の限界」は無い)。送るのは ELF のフラットなバイナリ(`llvm-objcopy -O binary`)。
- 「戻った」ことは ROM が教えてくれない(`tbyb_and_update_info` の OTHER_ERASED は確定時の版下げ消去の印で別物)。なので、試しの再起動の前に、離れる区画をウォッチドッグの scratch 0/1 に書いておく。ウォッチドッグのリセットでは残り、電源を切ると消える(試し中に抜くと、黙って前の区画に戻る)。
- 2026-11-21 に Pico 2 で確かめた: 区画表、A への書き込み、`PING` / `DEVICE` / `AUTH`(署名は ed25519 で検証)、電源を入れ直しても鍵が残ること、シリアル OTA の A⇄B と `OTA CONFIRM`。

## Pico 2 での配線

基板(RP2354A)と同じピン割り当て(UART0 = GP0 TX / GP1 RX、IRQ = GP2、FP008 の赤外線センサーの設定パッドを試すときだけ UART1 RX = GP5)。図は `docs/mkwiring.py <出力先>` で作り直せる。

### FP008

![FP008 と Pico 2 の配線](docs/wiring-fp008.svg)

### FP001S

![FP001S と Pico 2 の配線](docs/wiring-fp001s.svg)

### 2 台同時(FP001S は PL2303 の USB-TTL で)

ファームの UART はモジュール 1 台ぶん。2 台を同時に試すときは FP008 を Pico 2 に、FP001S を PL2303 の USB-TTL ケーブル(3.3V)で PC に直接つなぐ。

![FP008 と FP001S を同時に](docs/wiring-dual.svg)

## 工場での書き込み(1 回だけ)

1. BOOTSEL で起動(Pico 2 はボタンを押しながら USB、t3 は TP1 と TP2 をショートして電源)
2. 区画表: `picotool partition create partition_table.json pt.uf2` → `picotool load pt.uf2` → `picotool reboot -u`(BOOTSEL のまま区画表を効かせる)
3. ファーム: `python3 bought.py <elf> fw.elf` → `picotool load -x -t elf fw.elf`(A 区画に入る)。**ELF をそのまま書くと起動しない**: イメージは TBYB の印つきで、ROM は印つきを OTA 直後の更新の再起動でしか選ばない(普通の起動では BOOTSEL に落ちる)。`bought.py` はその 1 ビットを落とした「確定済み」の写しを作る(`OTA CONFIRM` の確定がフラッシュに書くのと同じ変化。ハッシュも署名も無いので他は同じ)
4. 起動したら `AUTH KEYGEN` → `AUTH PUBKEY` を読んでサーバーに登録

区画表の無い(`picotool load` だけで 0x0 に入れた)開発中の機体は、シリアル OTA を `OTA ERR begin` で断る。

## ビルドと書き込み

ルートの ESP のワークスペースとは別(stable + `thumbv8m.main-none-eabihf`、このディレクトリの `rust-toolchain.toml` / `.cargo/config.toml`)。

```sh
cd crates/fp001s-rp2354
cargo build --release
# BOOTSEL(Pico 2 はボタンを押しながら USB、t3 は TP1 と TP2 をショートして電源)で
cargo run --release   # runner = ./run.sh: bought.py で確定済みの写しにして picotool load
```

## Linux で触るとき

- ModemManager が新しい `ttyACM` を開いて AT を送り、起動直後の `EVT` を先に読んでしまう。VID 2e8a を外す: `echo 'ATTRS{idVendor}=="2e8a", ENV{ID_MM_DEVICE_IGNORE}="1"' | sudo tee /etc/udev/rules.d/99-rp2350-no-mm.rules && sudo udevadm control --reload`
- tty は開いた直後だけエコーが効いていて、pyserial は開くときに受信を捨てる。端末は接続から 200 ms 待ってから `EVT` を送る(`tell_boot`)
