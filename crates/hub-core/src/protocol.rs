//! ホストリンク行プロトコルの解析 (純粋部分)。
//!
//! I/O・画面遷移・NVS 保存などの副作用は firmware 側 (host_link.rs) が担い、
//! ここでは「1 行 → コマンド or エラー応答文字列」の変換のみを行う。

/// M-Bus 5V を Core 側から出すか (`BUS5V AUTO|ON|OFF`。NVS 保存、既定 `Auto`)。
///
/// #200/#201 で入れたこの設定は #203 で一度廃止したが、**PoE の現場は `OFF` に
/// して運用していた**。読む側だけが消えて NVS の値が無視され、固定動作に
/// 置き換わった結果、現場の端末が PoE 単独給電で起動しなくなった (#254)。
/// 設定を戻し、**既定は #203 以降の固定動作 (= `Auto`) のまま**にする。
///
/// - `Auto` (既定): #203 以降の固定動作。**USB ホスト (PC) が列挙されていて、
///   かつ M-Bus が外部給電でない (`HubStatus::bus_in == Some(false)`) ときだけ**
///   出す。PC が居るなら VBUS がレールを支え、PC が落ちれば Core は手を引く
/// - `On`: 常に出す。**USB 電源アダプタ**で動かすベンチ (PC ではないので USB
///   ホストとして列挙されず `Auto` では出ない) に RS232M / LAN 13.2 を積む構成
///   向け (Refs #76)。★**PoE のベースを履いた機では使わないこと** — 同じ 5V
///   レールを両側から駆動することになり、バッテリーで突入を吸収できない
///   CoreS3 SE は PoE 単独給電で起動できなくなる。#203 は実機で
///   「`on` は PC 再起動中に PoE 単独で起動できない」を確認している
/// - `Off`: 常に出さない。**ベース側 (PoE) から給電する常設機はこれ** (#254)
///
/// 判定そのものは [`crate::usb5v::bus5v_sample`] に置く (hub-ui が呼ぶ)。
///
/// ★**NVS の保存値 (u8) は #203 以前と同じ対応を保つこと** — 現場が設定した値が
/// NVS (`bus5v` キー) にまだ残っているため、対応を変えると読み違える
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bus5vMode {
    #[default]
    Auto,
    On,
    Off,
}

impl Bus5vMode {
    /// NVS 保存値 (u8) から復元する。未知の値は既定 (`Auto`)
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::On,
            2 => Self::Off,
            _ => Self::Auto,
        }
    }

    /// NVS 保存値 (u8)
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::On => 1,
            Self::Off => 2,
        }
    }

    /// 応答・ログ用のラベル (`BUS5V MODE=auto`)
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// このホストコンソールを持つ機種 (Refs ippoan/alc-app#353)。
///
/// `DEVICE` 応答の名乗り (`DEVICE <label> VER=…`) と `ERR UNSUPPORTED (<label>)`
/// の両方をここ 1 か所から出す — 別々の文字列がそれぞれの口に散っていたのが
/// 「新しい機種が名乗りを書き忘れる」穴の根だった。
///
/// `label` は auth-worker の `DEVICE_KINDS` の key に揃えてある。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKind {
    /// M5Stack CoreS3 / CoreS3 SE (運行者タブ、シリアル署名認証)
    CoreS3,
    /// AtomS3 印刷ブリッジ
    AtomS3Print,
    /// NFC タイムカード端末
    Timecard,
    /// 警告デバイス (VoiceS3R)
    Alarm,
    /// 血圧計用 PC の測定台 (`atoms3-nfc` の VoiceS3R build)
    BpStation,
    /// 環境センサー端末 (VoiceS3R + ENV III、Wi-Fi)
    Env,
}

impl HostKind {
    /// `DEVICE <label> …` の 2 トークン目、`ERR UNSUPPORTED (<label>)` に使う
    /// 機械可読ラベル (auth-worker の `DEVICE_KINDS` の key と同じ語彙)
    pub fn label(self) -> &'static str {
        match self {
            Self::CoreS3 => "cores3",
            Self::AtomS3Print => "atoms3-print",
            Self::Timecard => "timecard",
            Self::Alarm => "alarm",
            Self::BpStation => "bp-station",
            Self::Env => "env",
        }
    }

    /// `AUTH TICKET` (ippoan/alc-app-s3#204) を出してよいか。この券は USB で
    /// 繋がった**運行者 PWA ブラウザ**への受け渡しが前提で、それが繋がるのは
    /// CoreS3 だけ (`alc-hub-drivers::console::handle_common` 参照)
    pub fn claim_ticket(self) -> bool {
        matches!(self, Self::CoreS3)
    }

    /// `DEVICE` 応答に `BOARD=<label>` を足すか。板種 (CoreS3 / CoreS3 SE) が
    /// 複数あるのは今のところ CoreS3 だけ ([`crate::board::BoardKind`])。
    /// 元は `STATUS` に載っていたが、板種は不変なので名乗りの側が筋
    /// (Refs ippoan/alc-app#353)
    pub fn has_board(self) -> bool {
        matches!(self, Self::CoreS3)
    }
}

/// ホスト (Windows PC / Android タブレット) からのコマンド
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    Ping,
    ShowQr { payload: String, timeout_ms: u64 },
    Measure,
    Result { ok: bool, value: String },
    ShowError { message: String },
    Reset,
    /// PC (運行者タブ) の点呼の今の段 (`OK STAGE <label>` を応答)。点呼画面の
    /// どの欄を強調するか・PC だけで進む段かを切り替える。結果は従来の `RESULT`
    Stage(HostStage),
    Rotate(u16),
    Status,
    /// 機種の名乗り (`DEVICE <kind> VER=<version>` を応答)。**全機種が
    /// `handle_common` で共通に答える** — `STATUS` と違い機種ごとの実装を
    /// 持たない (Refs ippoan/alc-app#353)
    Device,
    /// 設定のエクスポート (`CFG <json>` を応答)
    CfgGet,
    /// 設定のインポート (JSON は cfg::DeviceConfig::from_json で解釈)
    CfgSet { json: String },
    /// 保存済み Wi-Fi 設定での接続テスト (結果は `EVT WIFI_TEST ...`)
    WifiTest,
    /// 周りの Wi-Fi の一覧 (応答は [`crate::wifi_scan::line`])
    WifiScan,
    /// 環境センサー端末の送り先と鍵 (`ENV URL` / `ENV TOKEN`)
    Env(crate::env::EnvCommand),
    /// 血圧計のペアリングの受付を開く。登録は機種ごとに 1 台で、同じ機種だけを入れ替える
    /// ([`crate::bp_bonds`])。`clear` は先に BLE の全ボンドを消す (暗号化接続の復旧)
    ///
    /// `epoch_s` はホストの時計 (Unix 秒、省略可)。時計の無い機が血圧計の日時を合わせるのに使う
    BlePair {
        clear: bool,
        epoch_s: Option<u64>,
    },
    /// BLE ループの生存確認 (`BLE PONG …`、[`crate::device::ble_pong_line`])。
    /// 血圧の画面が 1 秒ごとに送り、BLE だけが止まった回を見つける
    BlePing,
    /// 血圧計として記録した 1 台分のボンドだけを外す (`BP UNBOND`、Refs ippoan/alc-app#401)。
    /// WS 下り command `bp_unbond` と同じ依頼の USB の口 — 他の機器のボンドは残し、
    /// ペアリング受付も開かない (`PAIR` との違い)。**CoreS3 だけが受ける**
    BpUnbond,
    /// device credential の直接注入 (USB 前提の provisioning — ホストが
    /// auth-worker `/device/pair` 系で取得した credential をシリアルで渡す)
    AuthSet {
        device_id: String,
        device_secret: String,
        tenant_id: String,
    },
    /// 保存済み device credential の破棄 (ローカルのみ。サーバ側 revoke は
    /// operator が auth-worker で行う)
    AuthUnpair,
    /// ペアリング状態の問い合わせ (`AUTH PAIRED ...` / `AUTH UNPAIRED` を応答)
    AuthStatus,
    /// auth-worker ベース URL の上書き (staging テスト用。NVS 保存)
    AuthUrl { url: String },
    /// 保存済み credential で device JWT を取得する自己診断
    AuthToken,
    /// 端末登録の一回券を auth-worker から取得する (ippoan/auth-worker#519、
    /// ippoan/alc-app-s3#204)。運行者 PWA が USB 経由で受け取り、管理者ログイン
    /// 無しで端末登録に使う。secret / JWT はホストへ出さず、券だけを返す
    AuthTicket,
    /// ed25519 鍵対を機体内で生成 (`FORCE` で既存を上書き)。秘密鍵は NVS のみ
    /// に留まり、USB には公開鍵しか出さない (Refs #205)
    AuthKeygen { force: bool },
    /// 生成済み公開鍵の提示 (`AUTH PUBKEY <base64url>` / 無ければエラー)
    AuthPubkey,
    /// サーバの nonce (小文字 hex 32 文字) に署名する。**署名対象は nonce その
    /// もの** — 管理者ログイン (`/auth/device-login`) がこの署名を使うので、
    /// ここに何かを足さないこと (Refs #249)
    AuthSign { nonce: String },
    /// サーバの nonce に**血圧計のボンド状態を束縛して**署名する (Refs #249)。
    /// キオスク端末の認証 (`/device/alarm-token`) 用で、[`HostCommand::AuthSign`]
    /// とは応答 prefix ごと別の口。古いファームは知らないコマンドとしてエラーを
    /// 返し、ホストが `AUTH SIGN` へフォールバックする
    AuthSignBp { nonce: String },
    /// cf-alc-recorder WS URL の上書き (staging テスト用。NVS 保存)
    WsUrl { url: String },
    /// WS 送信の状態問い合わせ (`WS CONNECTED=1 QUEUE=3 SEQ=42` を応答)
    WsStatus,
    /// Windows GW (alc-gw) ハブ URL の保存 (`GW URL ws://<GW-IP>:9000`。NVS)
    GwUrl { url: String },
    /// GW 接続の状態問い合わせ (`GW CONNECTED=1 URL=...` を応答)
    GwStatus,
    /// M-Bus 5V を Core 側から出すか (`BUS5V AUTO|ON|OFF`。NVS 保存、既定 AUTO)。
    /// hub-ui の i2c ループが 1 秒ごとに読むので、**反映は即時** (Refs #254)
    Bus5v { mode: Bus5vMode },
    /// M-Bus 5V 出力の問い合わせ
    /// (`BUS5V MODE=auto USB=1 OUT=1 BATTERY=0 BUS_IN=0` を応答)
    Bus5vStatus,
    /// 点呼に血圧を含めるか (`TENKO BP ON|OFF`。NVS 保存、既定 OFF = 保留)
    TenkoBp { enabled: bool },
    /// 点呼構成の問い合わせ (`TENKO BP=0` を応答)
    TenkoStatus,
    /// 画面 (運行者 PWA) が始めた測定の id (`TENKO MID <uuid>`、`OK TENKO MID` を応答)。点呼中に送る体温・血圧・
    /// アルコールの記録の payload に `measurement_id` として載せ、サーバが測定に結ぶ。点呼を抜ける・`STAGE NFC`・
    /// `RESET` で消える。NVS には保存しない
    TenkoMeasurement { id: String },
    /// Omron 血圧計 (HEM-6231T) を拾うか (`OMRON BP ON|OFF`。NVS 保存、既定 OFF)
    OmronBp { enabled: bool },
    /// Omron 構成の問い合わせ (`OMRON BP=0` を応答)
    OmronStatus,
    /// 体温計につなぐか (`THERMO ON|OFF`。**保存しない**、電源を入れたときは ON)。運行管理者の画面に
    /// いる間はホストが OFF にし、同じ机の運行者の端末に体温計の値を譲る (体温計は最初につないだ
    /// 1 台にだけ測定値を送る。Refs ippoan/alc-app-s3#352)
    Thermo { enabled: bool },
    /// 体温計につなぐかの問い合わせ (`THERMO=1` を応答)
    ThermoStatus,
    /// 本体の LED (VoiceS3R の LP5562) の明るさ (`LED <赤> <緑> <青> [<白>]`、各 0〜255)。
    /// 試験用: 挿した複数台のどれかを見分ける (ippoan/alc-app#436)。`OK LED …` / `ERR LED: …` を応答
    Led { r: u8, g: u8, b: u8, w: u8 },
    /// ヒープ状態の問い合わせ
    /// (`HEAP FREE_INT=<n> MIN_INT=<n> FREE_PSRAM=<n> ...` を応答、Refs #27)
    Heap,
    /// ヒープ詳細ダンプ: タスク別スタック余裕 + ヒープブロック概況
    /// (`HEAPDUMP ...` 複数行を応答)
    HeapDump,
    /// 直近ログの吸い出し: `.noinit` リング (crashlog.rs) の現在内容を
    /// `LOGDUMP ...` 複数行で応答する。クラッシュしていなくても呼べるため、
    /// 「LAN が切れた後に原因を取りに行く」用途に使う
    LogDump,
    /// OTA 更新: firmware (app 単体イメージ) の URL からダウンロードして
    /// もう一方の OTA スロットへ書き込み、再起動する (`EVT OTA_* ...` を出力)
    Ota { url: String },
    /// シリアル OTA の開始 (`OTA SERIAL <size> <flavor>`、Refs #279)。
    /// 受け入れたら端末は `OTA READY 4096 RX=8192` (チャンク長と、その機の受信リングの大きさ) を
    /// 返し、以後 `size` バイトを行に分けずそのまま受ける
    /// (docs/console-protocol.md の「シリアル OTA」)
    OtaSerial {
        size: u32,
        flavor: String,
    },
    /// シリアル OTA 後の確定 (`OTA CONFIRM`)。確定待ちでなくても
    /// `OTA CONFIRMED RX=8192` (`RX=` は受信リングの大きさ) を返す (冪等)
    OtaConfirm,
    /// PDF を URL から取得しプリンター 9100 (raw) へストリーミング印刷
    /// (印刷ブリッジ用。宛先は `PRINTER ADDR` で保存済みのもの。
    /// 進捗・結果は `EVT PRINT_* ...`)
    Print { url: String },
    /// プリンター宛先 `host:port` の保存 (NVS)。検証は printer::valid_addr
    PrinterAddr { addr: String },
    /// プリンター宛先の問い合わせ (`PRINTER <addr>` / `PRINTER UNSET` を応答)
    PrinterStatus,
    /// 点呼キオスク (ブラウザ) からの heartbeat (issue #135)。**返信しない**。
    ///
    /// 警告デバイスの「**沈黙を異常とみなす**」設計の入口。キオスクが 3 秒ごとに
    /// 自分の測定系 (FC-1200 / NFC ブリッジ) の生死を 1 ビットに畳んで送り、
    /// 途切れたら端末が自分の判断で鳴る (判定は [`crate::alarm`])。
    /// 命令駆動 (「鳴れ」を送る形) にしないのは、ブラウザ / PC が落ちた
    /// **一番危ないケースで鳴らない**ため (plan/standing-devices.md §4.1)。
    ///
    /// - `HB OK` … 正常
    /// - `HB NG <reason>` … キオスクが異常を自覚している (reason は表示用ラベル)
    /// - 末尾に任意で `call=1` / `call=0` … 点呼の呼び出し (plan §4.2 の案 B)
    /// - 末尾に任意で `grace=<秒>` (1〜120) … **この 1 回だけ**沈黙の猶予を広げる
    ///   (ブラウザが意図した reload の直前に送る、issue #192)。`call=` と順不同
    Heartbeat {
        ok: bool,
        reason: Option<String>,
        call: bool,
        grace: Option<u16>,
    },
    /// 監視停止 (`HB OFF`、`OK HB OFF` を返す)。沈黙警告を**次の `HB OK` まで
    /// 鳴らない**未武装に戻し、USB/JTAG reset を跨いで残す武装フラグも消す
    /// (検証や設置替えで PWA を繋がないときに鳴り続けるのを止める)
    HeartbeatOff,
    /// 指静脈モジュールで読み取る (ippoan/vein-match#20)。成功は 1 行の
    /// `VEIN CHARA <hex>`、失敗は `ERR VEIN <reason>` ([`crate::vein`])。
    /// `vein` feature を持たないビルドは `ERR VEIN: unsupported`
    VeinCapture,
    /// 案内音声を鳴らす (`OK VEIN SAY <x>`)。いつ何を鳴らすかはホストが決める
    VeinSay(crate::vein::VeinVoice),
    /// 指の有無を 1 回だけ問い合わせる (`VEIN FINGER?`)。応答は `VEIN FINGER 0|1` /
    /// `ERR VEIN UNSUPPORTED` / `ERR VEIN <reason>`。実機で指の状態コマンドが通るかの確認用
    VeinFingerQuery,
    /// 走っている照合を打ち切る (`VEIN CANCEL`、Refs yhonda-ohishi-alc/alc-app#676)。読み取りスレッドの列に積まず
    /// console が直接印を立てる ([`crate::vein::IdentifyGate`])。照合中なら応答はその照合が `ERR VEIN CANCELED`
    /// (自動の照合は `EVT VEIN AUTO ERR CANCELED`) で返し、照合が無ければ `VEIN CANCELED IDLE`
    VeinCancel,
    /// 試験用 (`VEIN TEST ENROLL|VERIFY|CLEAR <id>` / `VEIN TEST CAPACITY`)。モジュール自身の
    /// 登録と照合で撮像を確かめる診断。結果は 1 行 (`VEIN TEST …` / `ERR VEIN <reason>`)。
    /// id は 2〜9 だけ (VERIFY は 0 = 1:N も可)
    VeinTest(crate::vein::TestCommand),
    /// 本番の口 (`VEIN ENROLL <id>` / `VEIN IDENTIFY` / `VEIN SYNC WRITE|CLEAR …`、
    /// ippoan/alc-app#436 の M-b)。id は 10〜100 (2〜9 は試験用)。**`SYNC WRITE` は生体データを持つので Debug は大きさだけ**
    Vein(crate::vein::Command),
    /// `HCE VALUE <16 桁> <残り秒>` — 携帯 (HCE) への問いに使う値。RAM だけに持ち、残り秒で捨てる
    /// (`vein-gps` だけ、ippoan/alc-app#1250)
    HceValue {
        value: crate::phone_hce::Value,
        secs: u16,
    },
}

/// `VEIN TEST …` の本体 (`TEST` の後ろ)
fn parse_vein_test<'a>(mut it: impl Iterator<Item = &'a str>) -> Result<HostCommand, String> {
    use crate::vein::{parse_module_id, parse_test_id, TestCommand};
    const BAD_ID: &str = "ERR VEIN: TEST の ID は 2〜9 の数字だけです";
    const BAD_VERIFY: &str = "ERR VEIN: VERIFY の ID は 0 か 2〜100 の数字だけです";
    const BAD_CAPACITY: &str = "ERR VEIN: CAPACITY に引数は要りません";
    const BAD_SYSINFO: &str = "ERR VEIN: SYSINFO に引数は要りません";
    const BAD_DEBUG: &str = "ERR VEIN: DEBUG に引数は要りません";
    const BAD_READ: &str = "ERR VEIN: READ の ID は 2〜100 の数字だけです";
    const BAD_IMAGE: &str = "ERR VEIN: IMAGE に引数は要りません";
    const BAD_RAW: &str = "ERR VEIN: RAW <待ち ms (0〜30000)> <16 進 (1〜192 バイト)> です";
    const BAD_RAWQ: &str = "ERR VEIN: RAWQ <16 進 (1〜192 バイト)> です";
    const BAD_RAWGAP: &str = "ERR VEIN: RAWGAP <ms (0〜1000)> です";
    const BAD_BAUD: &str = "ERR VEIN: BAUD <0〜4> です (0=9600 1=19200 2=38400 3=57600 4=115200)";
    let verb = it.next().map(|s| s.to_ascii_uppercase());
    let args: Vec<&str> = it.collect();
    match (verb.as_deref(), args.as_slice()) {
        // VERIFY だけ ID 0 (1:N) と本番の ID (10〜100) も通す。照合は読むだけで登録を書き換えないので、
        // 同期で書いた記録を 1:1 で試せる (撮れた合図のビープもファームが鳴らす)。
        // ENROLL 0 / CLEAR 0 は意味が違うので開かない
        (Some("VERIFY"), [id]) => (*id == "0")
            .then_some(0)
            .or_else(|| parse_test_id(id))
            .or_else(|| parse_module_id(id))
            .map(|id| HostCommand::VeinTest(TestCommand::Verify(id)))
            .ok_or_else(|| BAD_VERIFY.into()),
        (Some("VERIFY"), _) => Err(BAD_VERIFY.into()),
        (Some("CAPACITY"), []) => Ok(HostCommand::VeinTest(TestCommand::Capacity)),
        (Some("CAPACITY"), _) => Err(BAD_CAPACITY.into()),
        (Some("SYSINFO"), []) => Ok(HostCommand::VeinTest(TestCommand::SysInfo)),
        (Some("SYSINFO"), _) => Err(BAD_SYSINFO.into()),
        (Some("DEBUG"), []) => Ok(HostCommand::VeinTest(TestCommand::Debug)),
        (Some("DEBUG"), _) => Err(BAD_DEBUG.into()),
        (Some("READ"), [id]) => parse_test_id(id)
            .or_else(|| parse_module_id(id))
            .map(|id| HostCommand::VeinTest(TestCommand::Read(id)))
            .ok_or_else(|| BAD_READ.into()),
        (Some("READ"), _) => Err(BAD_READ.into()),
        (Some("IMAGE"), []) => Ok(HostCommand::VeinTest(TestCommand::Image)),
        (Some("IMAGE"), _) => Err(BAD_IMAGE.into()),
        (Some("RAW"), [wait, hex]) => wait
            .parse::<u32>()
            .ok()
            .filter(|w| *w <= crate::vein::RAW_WAIT_MAX_MS && wait.bytes().all(|c| c.is_ascii_digit()))
            .zip(decode_hex(hex).filter(|b| b.len() <= crate::vein::RAW_SEND_MAX))
            .map(|(wait_ms, bytes)| HostCommand::VeinTest(TestCommand::Raw { wait_ms, bytes }))
            .ok_or_else(|| BAD_RAW.into()),
        (Some("RAW"), _) => Err(BAD_RAW.into()),
        (Some("RAWQ"), [hex]) => decode_hex(hex)
            .filter(|b| b.len() <= crate::vein::RAW_SEND_MAX)
            .map(|bytes| HostCommand::VeinTest(TestCommand::RawQueue(bytes)))
            .ok_or_else(|| BAD_RAWQ.into()),
        (Some("RAWQ"), _) => Err(BAD_RAWQ.into()),
        (Some("RAWGAP"), [ms]) => ms
            .parse::<u32>()
            .ok()
            .filter(|v| *v <= crate::vein::RAW_GAP_MAX_MS && ms.bytes().all(|c| c.is_ascii_digit()))
            .map(|v| HostCommand::VeinTest(TestCommand::RawGap(v)))
            .ok_or_else(|| BAD_RAWGAP.into()),
        (Some("RAWGAP"), _) => Err(BAD_RAWGAP.into()),
        (Some("BAUD"), [n]) => n
            .parse::<u8>()
            .ok()
            .filter(|v| usize::from(*v) < crate::vein::BAUD_RATES.len() && n.len() == 1)
            .map(|v| HostCommand::VeinTest(TestCommand::Baud(v)))
            .ok_or_else(|| BAD_BAUD.into()),
        (Some("BAUD"), _) => Err(BAD_BAUD.into()),
        (Some(v @ ("ENROLL" | "CLEAR")), [id]) => {
            let make: fn(u32) -> TestCommand = if v == "ENROLL" { TestCommand::Enroll } else { TestCommand::Clear };
            parse_test_id(id).map(|id| HostCommand::VeinTest(make(id))).ok_or_else(|| BAD_ID.into())
        }
        (Some("ENROLL" | "CLEAR"), _) => Err(BAD_ID.into()),
        _ => Err("ERR VEIN: TEST には ENROLL|VERIFY|CLEAR|CAPACITY|SYSINFO|IMAGE|DEBUG|RAW|RAWQ|RAWGAP|BAUD が必要です".into()),
    }
}

/// `VEIN SYNC …` の本体 (`SYNC` の後ろ)。**エラー文には受け取った語を含めない**
/// (`WRITE` の hex を行に残さないため)
fn parse_vein_sync<'a>(mut it: impl Iterator<Item = &'a str>) -> Result<crate::vein::Command, String> {
    use crate::vein::{parse_module_id, Command, WriteCommand, WRITE_LINE_MAX};
    const BAD_SYNC: &str = "ERR VEIN: SYNC は WRITE <id> [STUDY] <offset> <hex> / WRITE <id> [STUDY] END / CLEAR <id> / INFO / READ <id> STUDY です (ID は 10〜100、hex は 192 バイトまで)";
    let verb = it.next().map(|s| s.to_ascii_uppercase());
    let args: Vec<&str> = it.collect();
    let parsed = match (verb.as_deref(), args.as_slice()) {
        (Some("CLEAR"), [id]) => parse_module_id(id).map(Command::SyncClear),
        (Some("INFO"), []) => Some(Command::SyncInfo),
        (Some("READ"), [id, study]) if study.eq_ignore_ascii_case("STUDY") => {
            parse_module_id(id).map(Command::SyncReadStudy)
        }
        (Some("WRITE"), [id, rest @ ..]) => {
            // `<id>` の直後の `STUDY` は覚え込みごとの記録 (上限・下限だけが変わる)
            let (study, rest) = match rest {
                [s, rest @ ..] if s.eq_ignore_ascii_case("STUDY") => (true, rest),
                _ => (false, rest),
            };
            match rest {
                [end] if end.eq_ignore_ascii_case("END") => {
                    parse_module_id(id).map(|id| Command::SyncWrite(WriteCommand::End { id, study }))
                }
                [offset, hex] => {
                    let offset = offset.bytes().all(|b| b.is_ascii_digit()).then(|| offset.parse::<usize>().ok());
                    match (parse_module_id(id), offset.flatten(), decode_hex(hex)) {
                        (Some(id), Some(offset), Some(data)) if data.len() <= WRITE_LINE_MAX => {
                            Some(Command::SyncWrite(WriteCommand::Chunk { id, offset, data, study }))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    };
    parsed.ok_or_else(|| BAD_SYNC.into())
}

/// 16 進 (大小どちらも) をバイト列に直す。空・奇数長・16 進でない文字があれば `None`
fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| char::from(c).to_digit(16).map(|d| d as u8);
    if s.is_empty() || s.len() & 1 == 1 {
        return None;
    }
    s.as_bytes()
        .chunks_exact(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect()
}

/// PC (運行者タブ) の点呼の段 (`STAGE NFC|TEMP|ALCOHOL|CARINS|PC`)。
/// CoreS3 の点呼画面を PC の流れに合わせるためだけに使う
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStage {
    /// 免許証待ち → 待機画面
    Nfc,
    /// 体温
    Temp,
    /// アルコール (FC-1200)
    Alcohol,
    /// 電子車検証をタップするか PC で選ぶ段 (免許証の次、#135)
    Carins,
    /// PC の画面だけで進む段 (顔認証・自己申告・日常点検など)
    Pc,
}

impl HostStage {
    /// `OK STAGE <label>` に載せる機械可読ラベル
    pub fn label(self) -> &'static str {
        match self {
            Self::Nfc => "nfc",
            Self::Temp => "temp",
            Self::Alcohol => "alcohol",
            Self::Carins => "carins",
            Self::Pc => "pc",
        }
    }
}

/// heartbeat の理由ラベルとして許す形か (`[a-z0-9_]+`)。
///
/// **`EVT ALARM cause=ng:<reason>` に素通しで出る**ので、空白・大文字・記号は
/// ここで弾いて行プロトコルを壊させない
pub fn valid_hb_reason(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// 画面向きとして有効な角度か
pub fn valid_rotation(deg: u16) -> bool {
    matches!(deg, 0 | 90 | 180 | 270)
}

/// `PAIR` の後ろ (`[CLEAR] [<Unix 秒>]`)
fn ble_pair<'a>(mut args: impl Iterator<Item = &'a str>) -> HostCommand {
    let mut arg = args.next();
    let clear = arg.is_some_and(|a| a.eq_ignore_ascii_case("CLEAR"));
    if clear {
        arg = args.next();
    }
    HostCommand::BlePair {
        clear,
        epoch_s: arg.and_then(|a| a.parse().ok()),
    }
}

/// 1 行を解析する。
///
/// - 空行 → `Ok(None)` (無視)
/// - 解析エラー → `Err(ホストへ返す ERR 応答行)`
pub fn parse_line(line: &str, default_qr_timeout_ms: u64) -> Result<Option<HostCommand>, String> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let mut it = line.split_whitespace();
    let cmd = it.next().unwrap_or("").to_ascii_uppercase();
    let command = match cmd.as_str() {
        "PING" => HostCommand::Ping,
        "QR" => match it.next() {
            Some(payload) => {
                let timeout_ms = it
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|s| s * 1000)
                    .unwrap_or(default_qr_timeout_ms);
                HostCommand::ShowQr {
                    payload: payload.to_string(),
                    timeout_ms,
                }
            }
            None => return Err("ERR QR: payload がありません".into()),
        },
        "MEASURE" => HostCommand::Measure,
        "RESULT" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some(v @ ("OK" | "NG")) => HostCommand::Result {
                ok: v == "OK",
                value: it.next().unwrap_or("").to_string(),
            },
            _ => return Err("ERR RESULT: OK|NG が必要です".into()),
        },
        "ERROR" => HostCommand::ShowError {
            message: line
                .splitn(2, char::is_whitespace)
                .nth(1)
                .unwrap_or("")
                .trim()
                .to_string(),
        },
        "RESET" => HostCommand::Reset,
        "ROTATE" => match it.next().and_then(|s| s.parse::<u16>().ok()) {
            Some(deg) if valid_rotation(deg) => HostCommand::Rotate(deg),
            _ => return Err("ERR ROTATE: 0|90|180|270 が必要です".into()),
        },
        "STATUS" => HostCommand::Status,
        "ENV" => HostCommand::Env(crate::env::EnvCommand::parse(&line[cmd.len()..])?),
        "DEVICE" => HostCommand::Device,
        "HEAP" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            None => HostCommand::Heap,
            Some("DUMP") => HostCommand::HeapDump,
            _ => return Err("ERR HEAP: 引数は DUMP のみ (無引数 = 概況)".into()),
        },
        // 直近ログの吸い出し (障害の事後解析用。crashlog.rs のリング)
        "LOG" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("DUMP") => HostCommand::LogDump,
            _ => return Err("ERR LOG: 引数は DUMP のみ".into()),
        },
        // OTA 更新 (URL は大文字小文字を保持)
        "OTA" => match it.next() {
            // シリアル OTA (Refs #279)。URL より先に拾う
            Some(sub) if sub.eq_ignore_ascii_case("SERIAL") => {
                let size = it.next().and_then(|s| s.parse::<u32>().ok());
                match (size, it.next(), it.next()) {
                    (Some(size), Some(flavor), None) => HostCommand::OtaSerial {
                        size,
                        flavor: flavor.to_string(),
                    },
                    _ => return Err("ERR OTA: SERIAL には <size> <flavor> が必要です".into()),
                }
            }
            Some(sub) if sub.eq_ignore_ascii_case("CONFIRM") => match it.next() {
                None => HostCommand::OtaConfirm,
                Some(tok) => return Err(format!("ERR OTA: 余分なトークンです: {tok}")),
            },
            Some(url) if url.starts_with("https://") || url.starts_with("http://") => {
                HostCommand::Ota {
                    url: url.to_string(),
                }
            }
            _ => return Err("ERR OTA: http(s):// で始まる firmware URL が必要です".into()),
        },
        // 印刷 (URL は大文字小文字を保持。宛先は PRINTER ADDR で事前設定)
        "PRINT" => match it.next() {
            Some(url) if url.starts_with("https://") || url.starts_with("http://") => {
                HostCommand::Print {
                    url: url.to_string(),
                }
            }
            _ => return Err("ERR PRINT: http(s):// で始まる PDF URL が必要です".into()),
        },
        "PRINTER" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("ADDR") => match it.next() {
                Some(addr) if crate::printer::valid_addr(addr) => HostCommand::PrinterAddr {
                    addr: addr.to_string(),
                },
                _ => return Err("ERR PRINTER: ADDR には host:port が必要です".into()),
            },
            Some("STATUS") => HostCommand::PrinterStatus,
            _ => return Err("ERR PRINTER: ADDR|STATUS が必要です".into()),
        },
        "CFG" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("GET") => HostCommand::CfgGet,
            Some("SET") => {
                // JSON は空白を含み得るため 3 トークン目以降を丸ごと取る
                let json = line
                    .splitn(3, char::is_whitespace)
                    .nth(2)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if json.is_empty() {
                    return Err("ERR CFG: SET に JSON がありません".into());
                }
                HostCommand::CfgSet { json }
            }
            _ => return Err("ERR CFG: GET|SET が必要です".into()),
        },
        "WIFI" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("TEST") => HostCommand::WifiTest,
            Some("SCAN") => HostCommand::WifiScan,
            _ => return Err("ERR WIFI: TEST|SCAN が必要です".into()),
        },
        // 測定データの WS 送信 (cf-alc-recorder)
        "WS" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("STATUS") => HostCommand::WsStatus,
            Some("URL") => match it.next() {
                Some(url) if url.starts_with("wss://") || url.starts_with("ws://") => {
                    HostCommand::WsUrl {
                        url: url.to_string(),
                    }
                }
                _ => return Err("ERR WS: URL には ws(s):// で始まる URL が必要です".into()),
            },
            _ => return Err("ERR WS: URL|STATUS が必要です".into()),
        },
        // Windows GW (alc-gw) 連携 (gw_link.rs)
        "GW" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("STATUS") => HostCommand::GwStatus,
            Some("URL") => match it.next() {
                Some(url) if url.starts_with("ws://") || url.starts_with("wss://") => {
                    HostCommand::GwUrl {
                        url: url.to_string(),
                    }
                }
                _ => return Err("ERR GW: URL には ws(s):// で始まる URL が必要です".into()),
            },
            _ => return Err("ERR GW: URL|STATUS が必要です".into()),
        },
        // M-Bus 5V を Core 側から出すか (power.rs set_ext_5v_out)。
        // PoE ベースのように自前で 5V を供給するベースでは OFF にする (#254)
        "BUS5V" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("STATUS") => HostCommand::Bus5vStatus,
            Some("AUTO") => HostCommand::Bus5v {
                mode: Bus5vMode::Auto,
            },
            Some("ON") | Some("1") => HostCommand::Bus5v {
                mode: Bus5vMode::On,
            },
            Some("OFF") | Some("0") => HostCommand::Bus5v {
                mode: Bus5vMode::Off,
            },
            _ => return Err("ERR BUS5V: AUTO|ON|OFF|STATUS が必要です".into()),
        },
        // 点呼の構成 (血圧はオプション、tenko.rs)
        "TENKO" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("STATUS") => HostCommand::TenkoStatus,
            Some("BP") => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
                Some("ON") | Some("1") => HostCommand::TenkoBp { enabled: true },
                Some("OFF") | Some("0") => HostCommand::TenkoBp { enabled: false },
                _ => return Err("ERR TENKO: BP には ON|OFF が必要です".into()),
            },
            Some("MID") => match it.next() {
                Some(id) if crate::session::is_valid_measurement_id(id) => HostCommand::TenkoMeasurement {
                    id: id.to_ascii_lowercase(),
                },
                _ => return Err("ERR TENKO: MID には測定の id (uuid) が必要です".into()),
            },
            _ => return Err("ERR TENKO: BP|STATUS|MID が必要です".into()),
        },
        // Omron 血圧計 (HEM-6231T) を拾うか (hub-ble)
        "OMRON" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("STATUS") => HostCommand::OmronStatus,
            Some("BP") => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
                Some("ON") | Some("1") => HostCommand::OmronBp { enabled: true },
                Some("OFF") | Some("0") => HostCommand::OmronBp { enabled: false },
                _ => return Err("ERR OMRON: BP には ON|OFF が必要です".into()),
            },
            _ => return Err("ERR OMRON: BP|STATUS が必要です".into()),
        },
        // 体温計につなぐか (hub-ble。保存しない)
        "THERMO" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("STATUS") => HostCommand::ThermoStatus,
            Some("ON") | Some("1") => HostCommand::Thermo { enabled: true },
            Some("OFF") | Some("0") => HostCommand::Thermo { enabled: false },
            _ => return Err("ERR THERMO: ON|OFF|STATUS が必要です".into()),
        },
        // 本体の LED (VoiceS3R の LP5562)。白は省略できる (0)
        "LED" => {
            const BAD_LED: &str = "ERR LED: LED <赤> <緑> <青> [<白>] (各 0〜255) です";
            let vals: Vec<&str> = it.by_ref().collect();
            let nums: Option<Vec<u8>> = vals.iter().map(|v| v.parse::<u8>().ok()).collect();
            match nums.as_deref() {
                Some([r, g, b]) => HostCommand::Led { r: *r, g: *g, b: *b, w: 0 },
                Some([r, g, b, w]) => HostCommand::Led { r: *r, g: *g, b: *b, w: *w },
                _ => return Err(BAD_LED.into()),
            }
        }
        // PC (運行者タブ) の点呼の段。点呼画面を PC の流れに合わせる (hub-ui)
        "STAGE" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("NFC") => HostCommand::Stage(HostStage::Nfc),
            Some("TEMP") => HostCommand::Stage(HostStage::Temp),
            Some("ALCOHOL") => HostCommand::Stage(HostStage::Alcohol),
            Some("CARINS") => HostCommand::Stage(HostStage::Carins),
            Some("PC") => HostCommand::Stage(HostStage::Pc),
            _ => return Err("ERR STAGE: NFC|TEMP|ALCOHOL|CARINS|PC が必要です".into()),
        },
        // 点呼キオスクからの heartbeat (警告デバイス、issue #135)。返信はしない
        "HB" => {
            let ok = match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
                Some("OK") => true,
                Some("NG") => false,
                Some("OFF") => {
                    if let Some(tok) = it.next() {
                        return Err(format!("ERR HB: 余分なトークンです: {tok}"));
                    }
                    return Ok(Some(HostCommand::HeartbeatOff));
                }
                _ => return Err("ERR HB: OK|NG|OFF が必要です".into()),
            };
            let mut reason: Option<String> = None;
            let mut call = false;
            let mut grace: Option<u16> = None;
            for tok in it {
                if let Some(v) = tok.strip_prefix("call=") {
                    match v {
                        "1" => call = true,
                        "0" => call = false,
                        _ => return Err("ERR HB: call= には 0|1 が必要です".into()),
                    }
                } else if let Some(v) = tok.strip_prefix("grace=") {
                    // 意図した reload の猶予 (issue #192)。上限は reload → 再接続に
                    // 現実的な範囲に絞る — 大きすぎると本当の沈黙を見逃す
                    match v.parse::<u16>() {
                        Ok(secs) if (1..=120).contains(&secs) => grace = Some(secs),
                        _ => return Err("ERR HB: grace= には 1〜120 が必要です".into()),
                    }
                } else if reason.is_some() {
                    return Err(format!("ERR HB: 余分なトークンです: {tok}"));
                } else if valid_hb_reason(tok) {
                    reason = Some(tok.to_string());
                } else {
                    return Err("ERR HB: reason は [a-z0-9_]+ のみです".into());
                }
            }
            HostCommand::Heartbeat {
                ok,
                reason,
                call,
                grace,
            }
        }
        // 指静脈 (Vein Station の `vein` feature、ippoan/vein-match#20)
        "VEIN" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("CAPTURE") => HostCommand::VeinCapture,
            Some("SAY") => match it.next().and_then(crate::vein::VeinVoice::parse) {
                Some(v) => HostCommand::VeinSay(v),
                None => {
                    return Err("ERR VEIN: SAY には PLACE|AGAIN|ENROLLED|FAILED が必要です".into())
                }
            },
            Some("FINGER?") => HostCommand::VeinFingerQuery,
            Some("CANCEL") => match it.next() {
                None => HostCommand::VeinCancel,
                Some(_) => return Err("ERR VEIN: CANCEL に引数は要りません".into()),
            },
            Some("TEST") => parse_vein_test(&mut it)?,
            // 本数は省略で既定 (4)。1〜6 を選べる (この機種の 1 人あたりの枠)
            Some("ENROLL") => {
                let id = it.next().and_then(crate::vein::parse_module_id);
                let templates = match it.next() {
                    None => Some(crate::vein::ENROLL_TEMPLATES_PRODUCTION),
                    Some(n) if n.len() == 1 => {
                        n.parse::<u8>().ok().filter(|n| (1..=crate::vein::ENROLL_TEMPLATES_MAX).contains(n))
                    }
                    Some(_) => None,
                };
                match (id, templates, it.next()) {
                    (Some(id), Some(templates), None) => HostCommand::Vein(crate::vein::Command::Enroll(id, templates)),
                    _ => return Err("ERR VEIN: ENROLL は <ID 10〜100> [<本数 1〜6>] です".into()),
                }
            }
            // `KEEP` は置いた 1 回の指を撮ってから照合し、当たれば記録も返す
            Some("IDENTIFY") => match (it.next().map(|s| s.to_ascii_uppercase()).as_deref(), it.next()) {
                (None, _) => HostCommand::Vein(crate::vein::Command::Identify),
                (Some("KEEP"), None) => HostCommand::Vein(crate::vein::Command::IdentifyKeep),
                (Some("KEEP"), Some(a)) if a.eq_ignore_ascii_case("ALL") && it.next().is_none() => {
                    HostCommand::Vein(crate::vein::Command::IdentifyKeepAll)
                }
                (Some("KEEP"), Some(a)) if a.eq_ignore_ascii_case("LATE") && it.next().is_none() => {
                    HostCommand::Vein(crate::vein::Command::IdentifyKeepLate)
                }
                _ => return Err("ERR VEIN: IDENTIFY は引数なしか KEEP [ALL|LATE] です".into()),
            },
            Some("VERIFY") => match (it.next().and_then(crate::vein::parse_module_id), it.next()) {
                (Some(id), None) => HostCommand::Vein(crate::vein::Command::Verify(id)),
                _ => return Err("ERR VEIN: VERIFY の ID は 10〜100 の数字だけです".into()),
            },
            Some("SYNC") => HostCommand::Vein(parse_vein_sync(&mut it)?),
            // 照合の厳しさ (安全レベル)。引数なしは読む、0〜2 は書く
            Some("SECURITY") => match (it.next(), it.next()) {
                (None, None) => HostCommand::Vein(crate::vein::Command::Security(None)),
                (Some(v), None) if v.len() == 1 && v.bytes().all(|b| (b'0'..=b'0' + crate::vein::SECURITY_LEVEL_MAX).contains(&b)) => {
                    HostCommand::Vein(crate::vein::Command::Security(Some(v.as_bytes()[0] - b'0')))
                }
                _ => return Err("ERR VEIN: SECURITY は引数なし (読む) か 0〜2 です".into()),
            },
            // 待機中の自動の照合 (Refs ippoan/alc-app#813)
            Some("AUTO") => match (
                it.next().map(|s| s.to_ascii_uppercase()).as_deref(),
                it.next().map(|n| n.parse::<u16>().ok().filter(|n| (1..=crate::vein::AUTO_SECS_MAX).contains(n))),
                it.next(),
            ) {
                (Some("OFF"), None, None) => HostCommand::Vein(crate::vein::Command::Auto(None)),
                (Some("ON"), Some(Some(n)), None) => HostCommand::Vein(crate::vein::Command::Auto(Some(n))),
                _ => return Err("ERR VEIN: AUTO は ON <1〜300> か OFF です".into()),
            },
            _ => return Err("ERR VEIN: CAPTURE|SAY|FINGER?|CANCEL|ENROLL|IDENTIFY|VERIFY|SYNC|SECURITY|AUTO|TEST が必要です".into()),
        },
        // 携帯 (HCE) への問いに使う値 (`vein-gps`、ippoan/alc-app#1250)。応答に中身を載せない
        "HCE" => {
            let args: Vec<&str> = it.by_ref().collect();
            let parsed = match args.as_slice() {
                [sub, value, secs] if sub.eq_ignore_ascii_case("VALUE") => {
                    crate::phone_hce::Value::parse(value).zip(crate::phone_hce::parse_secs(secs))
                }
                _ => None,
            };
            match parsed {
                Some((value, secs)) => HostCommand::HceValue { value, secs },
                None => return Err("ERR HCE VALUE".into()),
            }
        }
        // `PAIR [CLEAR] [<Unix 秒>]` または `BLE PAIR …`。読めない時刻は無いものとして扱う
        "PAIR" => ble_pair(it),
        "BLE" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("PAIR") => ble_pair(it),
            Some("PING") => HostCommand::BlePing,
            _ => return Err("ERR BLE: PAIR|PING が必要です".into()),
        },
        // 血圧計 1 台分のボンドを外す (Refs ippoan/alc-app#401)
        "BP" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("UNBOND") => HostCommand::BpUnbond,
            _ => return Err("ERR BP: UNBOND が必要です".into()),
        },
        // auth-worker デバイス登録 (BLE の PAIR とは別系統)
        "AUTH" => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("SET") => match (it.next(), it.next(), it.next()) {
                (Some(id), Some(secret), Some(tenant)) => HostCommand::AuthSet {
                    device_id: id.to_string(),
                    device_secret: secret.to_string(),
                    tenant_id: tenant.to_string(),
                },
                _ => {
                    return Err(
                        "ERR AUTH: SET には device_id device_secret tenant_id が必要です".into(),
                    )
                }
            },
            Some("UNPAIR") => HostCommand::AuthUnpair,
            Some("STATUS") => HostCommand::AuthStatus,
            Some("TOKEN") => HostCommand::AuthToken,
            Some("TICKET") => HostCommand::AuthTicket,
            Some("URL") => match it.next() {
                Some(url) if url.starts_with("https://") || url.starts_with("http://") => {
                    HostCommand::AuthUrl {
                        url: url.to_string(),
                    }
                }
                _ => return Err("ERR AUTH: URL には http(s):// で始まる URL が必要です".into()),
            },
            Some("KEYGEN") => match it.next().map(|s| s.to_ascii_uppercase()).as_deref() {
                None => HostCommand::AuthKeygen { force: false },
                Some("FORCE") => HostCommand::AuthKeygen { force: true },
                _ => return Err("ERR AUTH: KEYGEN の引数は FORCE のみです".into()),
            },
            Some("PUBKEY") => HostCommand::AuthPubkey,
            Some("SIGN") => match it.next() {
                Some(nonce) => HostCommand::AuthSign {
                    nonce: nonce.to_string(),
                },
                None => return Err("ERR AUTH: SIGN には nonce が必要です".into()),
            },
            Some("SIGNBP") => match it.next() {
                Some(nonce) => HostCommand::AuthSignBp {
                    nonce: nonce.to_string(),
                },
                None => return Err("ERR AUTH: SIGNBP には nonce が必要です".into()),
            },
            _ => {
                return Err(
                    "ERR AUTH: SET|UNPAIR|STATUS|TOKEN|TICKET|URL|KEYGEN|PUBKEY|SIGN|SIGNBP が必要です"
                        .into(),
                )
            }
        },
        _ => return Err(format!("ERR 不明なコマンド: {cmd}")),
    };
    Ok(Some(command))
}

/// 開発用ビルドの CoreS3 だけが受ける試験のコマンド `CRASH TEST abort|fault`
/// の種類 (Refs ippoan/alc-app#403)。C 側の異常で落ちたときの記録
/// (`EVT CRASH_INFO`) を、本番の最初の異常より前に実機で確かめるための口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashTest {
    /// C の `abort()` を呼ぶ
    Abort,
    /// 不正な番地へ書き込む (CPU 例外)
    Fault,
}

/// `CRASH …` の行を解析する。[`parse_line`] には足さない — 足すと、この口を
/// 持たない機種とビルドの「不明なコマンド」の応答が変わる。開発用ビルドの
/// CoreS3 の口だけが、[`parse_line`] より前にこれを呼ぶ。
///
/// - 先頭の語が `CRASH` でない → `None` (呼び元は今までどおり [`parse_line`] へ)
/// - `CRASH TEST abort|fault` → `Some(Ok(_))`
/// - それ以外の `CRASH …` → `Some(Err(ホストへ返す応答行))`
pub fn parse_crash_test(line: &str) -> Option<Result<CrashTest, &'static str>> {
    let mut it = line.split_whitespace();
    if !it.next()?.eq_ignore_ascii_case("CRASH") {
        return None;
    }
    let sub = it.next().map(|s| s.to_ascii_uppercase());
    let kind = it.next().map(|s| s.to_ascii_uppercase());
    Some(match (sub.as_deref(), kind.as_deref(), it.next()) {
        (Some("TEST"), Some("ABORT"), None) => Ok(CrashTest::Abort),
        (Some("TEST"), Some("FAULT"), None) => Ok(CrashTest::Fault),
        _ => Err("ERR CRASH TEST"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 60_000; // 既定タイムアウト

    #[test]
    fn empty_and_whitespace_lines_are_ignored() {
        assert_eq!(parse_line("", T), Ok(None));
        assert_eq!(parse_line("   ", T), Ok(None));
    }

    #[test]
    fn ping_is_case_insensitive() {
        assert_eq!(parse_line("ping", T), Ok(Some(HostCommand::Ping)));
    }

    #[test]
    fn qr_with_timeout() {
        assert_eq!(
            parse_line("QR https://example.com/t/abc 30", T),
            Ok(Some(HostCommand::ShowQr {
                payload: "https://example.com/t/abc".into(),
                timeout_ms: 30_000,
            }))
        );
    }

    #[test]
    fn qr_default_timeout() {
        assert_eq!(
            parse_line("QR token123", T),
            Ok(Some(HostCommand::ShowQr {
                payload: "token123".into(),
                timeout_ms: T,
            }))
        );
    }

    #[test]
    fn qr_without_payload_is_error() {
        assert!(parse_line("QR", T).is_err());
    }

    #[test]
    fn measure() {
        assert_eq!(parse_line("MEASURE", T), Ok(Some(HostCommand::Measure)));
    }

    #[test]
    fn result_ok_with_value() {
        assert_eq!(
            parse_line("RESULT OK 0.000", T),
            Ok(Some(HostCommand::Result {
                ok: true,
                value: "0.000".into(),
            }))
        );
    }

    #[test]
    fn result_ng_without_value() {
        assert_eq!(
            parse_line("RESULT ng", T),
            Ok(Some(HostCommand::Result {
                ok: false,
                value: "".into(),
            }))
        );
    }

    #[test]
    fn result_invalid_verdict_is_error() {
        assert!(parse_line("RESULT MAYBE", T).is_err());
        assert!(parse_line("RESULT", T).is_err());
    }

    #[test]
    fn error_with_and_without_message() {
        assert_eq!(
            parse_line("ERROR 通信に失敗しました", T),
            Ok(Some(HostCommand::ShowError {
                message: "通信に失敗しました".into(),
            }))
        );
        assert_eq!(
            parse_line("ERROR", T),
            Ok(Some(HostCommand::ShowError {
                message: "".into(),
            }))
        );
    }

    #[test]
    fn reset_and_status() {
        assert_eq!(parse_line("RESET", T), Ok(Some(HostCommand::Reset)));
        assert_eq!(parse_line("STATUS", T), Ok(Some(HostCommand::Status)));
    }

    #[test]
    fn device() {
        assert_eq!(parse_line("DEVICE", T), Ok(Some(HostCommand::Device)));
    }

    #[test]
    fn host_kind_labels() {
        assert_eq!(HostKind::CoreS3.label(), "cores3");
        assert_eq!(HostKind::AtomS3Print.label(), "atoms3-print");
        assert_eq!(HostKind::Timecard.label(), "timecard");
        assert_eq!(HostKind::Alarm.label(), "alarm");
        assert_eq!(HostKind::BpStation.label(), "bp-station");
    }

    #[test]
    fn host_kind_claim_ticket() {
        assert!(HostKind::CoreS3.claim_ticket());
        assert!(!HostKind::AtomS3Print.claim_ticket());
        assert!(!HostKind::Timecard.claim_ticket());
        assert!(!HostKind::Alarm.claim_ticket());
        assert!(!HostKind::BpStation.claim_ticket());
    }

    #[test]
    fn host_kind_has_board() {
        assert!(HostKind::CoreS3.has_board());
        assert!(!HostKind::AtomS3Print.has_board());
        assert!(!HostKind::Timecard.has_board());
        assert!(!HostKind::Alarm.has_board());
        assert!(!HostKind::BpStation.has_board());
    }

    #[test]
    fn heap() {
        assert_eq!(parse_line("HEAP", T), Ok(Some(HostCommand::Heap)));
        assert_eq!(parse_line("heap", T), Ok(Some(HostCommand::Heap)));
    }

    #[test]
    fn heap_dump() {
        assert_eq!(parse_line("HEAP DUMP", T), Ok(Some(HostCommand::HeapDump)));
        assert_eq!(parse_line("heap dump", T), Ok(Some(HostCommand::HeapDump)));
        assert!(parse_line("HEAP FULL", T).is_err());
    }

    #[test]
    fn log_dump() {
        assert_eq!(parse_line("LOG DUMP", T), Ok(Some(HostCommand::LogDump)));
        assert_eq!(parse_line("log dump", T), Ok(Some(HostCommand::LogDump)));
        // 無引数・未知の引数はどちらもエラー (HEAP と違い無引数の意味は無い)
        assert!(parse_line("LOG", T).is_err());
        assert!(parse_line("LOG TAIL", T).is_err());
    }

    #[test]
    fn ota_url_preserves_case() {
        assert_eq!(
            parse_line("OTA https://Ippoan.github.io/alc-app-s3/firmware/app.bin", T),
            Ok(Some(HostCommand::Ota {
                url: "https://Ippoan.github.io/alc-app-s3/firmware/app.bin".into(),
            }))
        );
        assert_eq!(
            parse_line("ota http://192.168.11.2:8000/app.bin", T),
            Ok(Some(HostCommand::Ota {
                url: "http://192.168.11.2:8000/app.bin".into(),
            }))
        );
    }

    #[test]
    fn ota_errors() {
        assert!(parse_line("OTA", T).is_err());
        assert!(parse_line("OTA ftp://x/app.bin", T).is_err());
        assert!(parse_line("OTA example.com/app.bin", T).is_err());
    }

    #[test]
    fn ota_serial() {
        assert_eq!(
            parse_line("OTA SERIAL 1048576 timecard-station", T),
            Ok(Some(HostCommand::OtaSerial {
                size: 1_048_576,
                flavor: "timecard-station".into(),
            }))
        );
        // 副語は大小を問わない。flavor はそのまま (照合は端末側)
        assert_eq!(
            parse_line("ota serial 300000 Timecard", T),
            Ok(Some(HostCommand::OtaSerial {
                size: 300_000,
                flavor: "Timecard".into(),
            }))
        );
    }

    #[test]
    fn ota_serial_errors() {
        let err = Err("ERR OTA: SERIAL には <size> <flavor> が必要です".to_string());
        assert_eq!(parse_line("OTA SERIAL", T), err);
        assert_eq!(parse_line("OTA SERIAL 1024", T), err);
        assert_eq!(parse_line("OTA SERIAL abc timecard", T), err);
        assert_eq!(parse_line("OTA SERIAL -1 timecard", T), err);
        assert_eq!(parse_line("OTA SERIAL 1024 timecard extra", T), err);
    }

    #[test]
    fn ota_confirm() {
        assert_eq!(
            parse_line("OTA CONFIRM", T),
            Ok(Some(HostCommand::OtaConfirm))
        );
        assert_eq!(parse_line("ota confirm", T), Ok(Some(HostCommand::OtaConfirm)));
        assert_eq!(
            parse_line("OTA CONFIRM now", T),
            Err("ERR OTA: 余分なトークンです: now".into())
        );
    }

    #[test]
    fn print_url_preserves_case() {
        assert_eq!(
            parse_line("PRINT https://Example.com/Tenko.pdf", T),
            Ok(Some(HostCommand::Print {
                url: "https://Example.com/Tenko.pdf".into(),
            }))
        );
        assert_eq!(
            parse_line("print http://192.168.11.2:8000/t.pdf", T),
            Ok(Some(HostCommand::Print {
                url: "http://192.168.11.2:8000/t.pdf".into(),
            }))
        );
    }

    #[test]
    fn print_errors() {
        assert!(parse_line("PRINT", T).is_err());
        assert!(parse_line("PRINT ftp://x/t.pdf", T).is_err());
        assert!(parse_line("PRINT example.com/t.pdf", T).is_err());
    }

    #[test]
    fn printer_addr_and_status() {
        assert_eq!(
            parse_line("PRINTER ADDR 192.168.11.60:9100", T),
            Ok(Some(HostCommand::PrinterAddr {
                addr: "192.168.11.60:9100".into(),
            }))
        );
        assert_eq!(
            parse_line("printer status", T),
            Ok(Some(HostCommand::PrinterStatus))
        );
    }

    #[test]
    fn printer_errors() {
        assert!(parse_line("PRINTER", T).is_err());
        assert!(parse_line("PRINTER ADDR", T).is_err());
        assert!(parse_line("PRINTER ADDR hostonly", T).is_err());
        assert!(parse_line("PRINTER ADDR host:0", T).is_err());
        assert!(parse_line("PRINTER RESET", T).is_err());
    }

    #[test]
    fn rotate_valid_angles() {
        for deg in [0u16, 90, 180, 270] {
            assert_eq!(
                parse_line(&format!("ROTATE {deg}"), T),
                Ok(Some(HostCommand::Rotate(deg)))
            );
        }
    }

    #[test]
    fn rotate_invalid_is_error() {
        assert!(parse_line("ROTATE 45", T).is_err());
        assert!(parse_line("ROTATE abc", T).is_err());
        assert!(parse_line("ROTATE", T).is_err());
    }

    #[test]
    fn valid_rotation_domain() {
        assert!(valid_rotation(0));
        assert!(!valid_rotation(45));
    }

    #[test]
    fn unknown_command_is_error() {
        assert_eq!(
            parse_line("FOO bar", T),
            Err("ERR 不明なコマンド: FOO".to_string())
        );
    }

    #[test]
    fn cfg_get_and_set() {
        assert_eq!(parse_line("CFG GET", T), Ok(Some(HostCommand::CfgGet)));
        assert_eq!(
            parse_line(r#"CFG SET {"rotation": 90, "wifi": null}"#, T),
            Ok(Some(HostCommand::CfgSet {
                json: r#"{"rotation": 90, "wifi": null}"#.into(),
            }))
        );
    }

    #[test]
    fn cfg_errors() {
        assert!(parse_line("CFG", T).is_err());
        assert!(parse_line("CFG PUT", T).is_err());
        assert!(parse_line("CFG SET", T).is_err());
        assert!(parse_line("CFG SET   ", T).is_err());
    }

    #[test]
    fn wifi_test() {
        assert_eq!(parse_line("WIFI TEST", T), Ok(Some(HostCommand::WifiTest)));
        assert_eq!(parse_line("WIFI SCAN", T), Ok(Some(HostCommand::WifiScan)));
        assert_eq!(
            parse_line("ENV URL https://env.example.com", T),
            Ok(Some(HostCommand::Env(crate::env::EnvCommand::Url(
                "https://env.example.com".into()
            ))))
        );
        assert!(parse_line("ENV", T).is_err());
        assert_eq!(HostKind::Env.label(), "env");
        assert!(parse_line("WIFI", T).is_err());
        assert!(parse_line("WIFI CONNECT", T).is_err());
    }

    #[test]
    fn ble_pair() {
        let pair = |epoch_s| {
            Ok(Some(HostCommand::BlePair {
                clear: false,
                epoch_s,
            }))
        };
        assert_eq!(parse_line("PAIR", T), pair(None));
        assert_eq!(parse_line("ble pair", T), pair(None));
        assert_eq!(parse_line("PAIR 1798337052", T), pair(Some(1_798_337_052)));
        assert_eq!(
            parse_line("BLE PAIR 1798337052", T),
            pair(Some(1_798_337_052))
        );
        assert_eq!(parse_line("PAIR x", T), pair(None));
        let clear = |epoch_s| {
            Ok(Some(HostCommand::BlePair {
                clear: true,
                epoch_s,
            }))
        };
        assert_eq!(parse_line("PAIR CLEAR", T), clear(None));
        assert_eq!(parse_line("pair clear 1798337052", T), clear(Some(1_798_337_052)));
        assert_eq!(parse_line("BLE PING", T), Ok(Some(HostCommand::BlePing)));
        assert_eq!(parse_line("ble ping", T), Ok(Some(HostCommand::BlePing)));
        assert!(parse_line("BLE", T).is_err());
        assert!(parse_line("BLE SCAN", T).is_err());
    }

    #[test]
    fn bp_unbond() {
        assert_eq!(parse_line("BP UNBOND", T), Ok(Some(HostCommand::BpUnbond)));
        assert_eq!(parse_line("bp unbond", T), Ok(Some(HostCommand::BpUnbond)));
        assert_eq!(
            parse_line("  BP   UNBOND  ", T),
            Ok(Some(HostCommand::BpUnbond))
        );
        assert_eq!(parse_line("BP", T), Err("ERR BP: UNBOND が必要です".into()));
        assert!(parse_line("BP STATUS", T).is_err());
        // `PAIR` (全ボンド消去 + 受付) とは別のコマンド
        assert_ne!(parse_line("PAIR", T), Ok(Some(HostCommand::BpUnbond)));
    }

    #[test]
    fn auth_subcommands() {
        assert_eq!(
            parse_line("auth unpair", T),
            Ok(Some(HostCommand::AuthUnpair))
        );
        assert_eq!(
            parse_line("AUTH STATUS", T),
            Ok(Some(HostCommand::AuthStatus))
        );
        assert_eq!(
            parse_line("AUTH TOKEN", T),
            Ok(Some(HostCommand::AuthToken))
        );
        assert_eq!(
            parse_line("AUTH TICKET", T),
            Ok(Some(HostCommand::AuthTicket))
        );
        assert_eq!(
            parse_line("auth ticket", T),
            Ok(Some(HostCommand::AuthTicket))
        );
    }

    #[test]
    fn auth_set_takes_three_args_case_preserved() {
        assert_eq!(
            parse_line("AUTH SET dev_AbC s3crET-xyz 11111111-2222-3333-4444-555555555555", T),
            Ok(Some(HostCommand::AuthSet {
                device_id: "dev_AbC".into(),
                device_secret: "s3crET-xyz".into(),
                tenant_id: "11111111-2222-3333-4444-555555555555".into(),
            }))
        );
        assert!(parse_line("AUTH SET", T).is_err());
        assert!(parse_line("AUTH SET id", T).is_err());
        assert!(parse_line("AUTH SET id secret", T).is_err());
        // 旧 QR ペアリングの PAIR は廃止 (USB provisioning に一本化)
        assert!(parse_line("AUTH PAIR", T).is_err());
    }

    #[test]
    fn auth_url_preserves_case() {
        assert_eq!(
            parse_line("AUTH URL https://Auth-Staging.ippoan.org", T),
            Ok(Some(HostCommand::AuthUrl {
                url: "https://Auth-Staging.ippoan.org".into(),
            }))
        );
        assert_eq!(
            parse_line("AUTH URL http://192.168.1.10:8787", T),
            Ok(Some(HostCommand::AuthUrl {
                url: "http://192.168.1.10:8787".into(),
            }))
        );
    }

    #[test]
    fn auth_errors() {
        assert!(parse_line("AUTH", T).is_err());
        assert!(parse_line("AUTH REVOKE", T).is_err());
        assert!(parse_line("AUTH URL", T).is_err());
        assert!(parse_line("AUTH URL ftp://x", T).is_err());
        assert!(parse_line("AUTH URL auth.ippoan.org", T).is_err());
    }

    #[test]
    fn auth_keygen_pubkey_sign() {
        assert_eq!(
            parse_line("AUTH KEYGEN", T),
            Ok(Some(HostCommand::AuthKeygen { force: false }))
        );
        assert_eq!(
            parse_line("auth keygen force", T),
            Ok(Some(HostCommand::AuthKeygen { force: true }))
        );
        assert!(parse_line("AUTH KEYGEN BOGUS", T).is_err());
        assert_eq!(parse_line("AUTH PUBKEY", T), Ok(Some(HostCommand::AuthPubkey)));
        assert_eq!(
            parse_line("AUTH SIGN 0123456789abcdef0123456789abcdef", T),
            Ok(Some(HostCommand::AuthSign {
                nonce: "0123456789abcdef0123456789abcdef".into(),
            }))
        );
        assert!(parse_line("AUTH SIGN", T).is_err());
    }

    /// `AUTH SIGNBP` は `AUTH SIGN` とは別の口 (Refs #249)。**`SIGN` に吸われない**
    #[test]
    fn parses_auth_signbp() {
        assert_eq!(
            parse_line("AUTH SIGNBP 0123456789abcdef0123456789abcdef", T),
            Ok(Some(HostCommand::AuthSignBp {
                nonce: "0123456789abcdef0123456789abcdef".into(),
            }))
        );
        // 小文字でも同じ (サブコマンドは大文字化して比べる)
        assert_eq!(
            parse_line("auth signbp 0123456789abcdef0123456789abcdef", T),
            Ok(Some(HostCommand::AuthSignBp {
                nonce: "0123456789abcdef0123456789abcdef".into(),
            }))
        );
        assert!(parse_line("AUTH SIGNBP", T).is_err());
    }

    #[test]
    fn ws_subcommands() {
        assert_eq!(parse_line("WS STATUS", T), Ok(Some(HostCommand::WsStatus)));
        assert_eq!(
            parse_line("ws url wss://alc-recorder-staging.ippoan.org/ws", T),
            Ok(Some(HostCommand::WsUrl {
                url: "wss://alc-recorder-staging.ippoan.org/ws".into(),
            }))
        );
        assert_eq!(
            parse_line("WS URL ws://192.168.1.10:8787/ws", T),
            Ok(Some(HostCommand::WsUrl {
                url: "ws://192.168.1.10:8787/ws".into(),
            }))
        );
    }

    #[test]
    fn ws_errors() {
        assert!(parse_line("WS", T).is_err());
        assert!(parse_line("WS SEND", T).is_err());
        assert!(parse_line("WS URL", T).is_err());
        assert!(parse_line("WS URL https://x/ws", T).is_err());
    }

    #[test]
    fn gw_subcommands() {
        assert_eq!(parse_line("GW STATUS", T), Ok(Some(HostCommand::GwStatus)));
        assert_eq!(
            parse_line("gw url ws://192.168.11.5:9000", T),
            Ok(Some(HostCommand::GwUrl {
                url: "ws://192.168.11.5:9000".into(),
            }))
        );
        assert_eq!(
            parse_line("GW URL wss://gw.example:9000", T),
            Ok(Some(HostCommand::GwUrl {
                url: "wss://gw.example:9000".into(),
            }))
        );
    }

    #[test]
    fn bus5v_mode_u8_mapping_is_unchanged() {
        // ★ NVS (`bus5v` キー) には現場が #203 以前に設定した値が残っている。
        // この対応を変えると残っている設定を読み違える (#254)
        assert_eq!(Bus5vMode::Auto.to_u8(), 0);
        assert_eq!(Bus5vMode::On.to_u8(), 1);
        assert_eq!(Bus5vMode::Off.to_u8(), 2);
        assert_eq!(Bus5vMode::from_u8(0), Bus5vMode::Auto);
        assert_eq!(Bus5vMode::from_u8(1), Bus5vMode::On);
        assert_eq!(Bus5vMode::from_u8(2), Bus5vMode::Off);
        // 未知の値・未設定は既定 (Auto = #203 以降の固定動作)
        assert_eq!(Bus5vMode::from_u8(3), Bus5vMode::Auto);
        assert_eq!(Bus5vMode::from_u8(255), Bus5vMode::Auto);
        assert_eq!(Bus5vMode::default(), Bus5vMode::Auto);
        assert_eq!(Bus5vMode::Auto.label(), "auto");
        assert_eq!(Bus5vMode::On.label(), "on");
        assert_eq!(Bus5vMode::Off.label(), "off");
    }

    #[test]
    fn bus5v_subcommands() {
        assert_eq!(
            parse_line("BUS5V STATUS", T),
            Ok(Some(HostCommand::Bus5vStatus))
        );
        assert_eq!(
            parse_line("BUS5V AUTO", T),
            Ok(Some(HostCommand::Bus5v {
                mode: Bus5vMode::Auto
            }))
        );
        assert_eq!(
            parse_line("BUS5V ON", T),
            Ok(Some(HostCommand::Bus5v {
                mode: Bus5vMode::On
            }))
        );
        assert_eq!(
            parse_line("bus5v off", T),
            Ok(Some(HostCommand::Bus5v {
                mode: Bus5vMode::Off
            }))
        );
        // 1/0 も受ける (他のトグル系コマンドと同じ)
        assert_eq!(
            parse_line("BUS5V 1", T),
            Ok(Some(HostCommand::Bus5v {
                mode: Bus5vMode::On
            }))
        );
        assert_eq!(
            parse_line("BUS5V 0", T),
            Ok(Some(HostCommand::Bus5v {
                mode: Bus5vMode::Off
            }))
        );
        assert!(parse_line("BUS5V", T).is_err());
        assert!(parse_line("BUS5V MAYBE", T).is_err());
    }

    #[test]
    fn tenko_subcommands() {
        assert_eq!(parse_line("TENKO STATUS", T), Ok(Some(HostCommand::TenkoStatus)));
        assert_eq!(
            parse_line("tenko bp on", T),
            Ok(Some(HostCommand::TenkoBp { enabled: true }))
        );
        assert_eq!(
            parse_line("TENKO BP 1", T),
            Ok(Some(HostCommand::TenkoBp { enabled: true }))
        );
        assert_eq!(
            parse_line("TENKO BP OFF", T),
            Ok(Some(HostCommand::TenkoBp { enabled: false }))
        );
        assert_eq!(
            parse_line("TENKO BP 0", T),
            Ok(Some(HostCommand::TenkoBp { enabled: false }))
        );
    }

    #[test]
    fn tenko_errors() {
        assert!(parse_line("TENKO", T).is_err());
        assert!(parse_line("TENKO TEMP ON", T).is_err());
        assert!(parse_line("TENKO BP", T).is_err());
        assert!(parse_line("TENKO BP MAYBE", T).is_err());
        assert!(parse_line("TENKO MID", T).is_err());
        assert!(parse_line("TENKO MID not-a-uuid", T).is_err());
    }

    #[test]
    fn tenko_measurement_id() {
        let id = "0F8B2C4E-1A2B-4C3D-8E9F-0123456789AB";
        let want = Ok(Some(HostCommand::TenkoMeasurement { id: id.to_ascii_lowercase() }));
        assert_eq!(parse_line(&format!("TENKO MID {id}"), T), want);
        assert_eq!(parse_line(&format!("tenko mid {}", id.to_ascii_lowercase()), T), want);
    }

    #[test]
    fn omron_subcommands() {
        assert_eq!(parse_line("THERMO STATUS", T), Ok(Some(HostCommand::ThermoStatus)));
        assert_eq!(parse_line("thermo on", T), Ok(Some(HostCommand::Thermo { enabled: true })));
        assert_eq!(parse_line("THERMO 1", T), Ok(Some(HostCommand::Thermo { enabled: true })));
        assert_eq!(parse_line("THERMO OFF", T), Ok(Some(HostCommand::Thermo { enabled: false })));
        assert_eq!(parse_line("THERMO 0", T), Ok(Some(HostCommand::Thermo { enabled: false })));
        assert!(parse_line("THERMO", T).is_err());
        assert!(parse_line("THERMO MAYBE", T).is_err());
        assert_eq!(parse_line("OMRON STATUS", T), Ok(Some(HostCommand::OmronStatus)));
        assert_eq!(
            parse_line("omron bp on", T),
            Ok(Some(HostCommand::OmronBp { enabled: true }))
        );
        assert_eq!(
            parse_line("OMRON BP 1", T),
            Ok(Some(HostCommand::OmronBp { enabled: true }))
        );
        assert_eq!(
            parse_line("OMRON BP OFF", T),
            Ok(Some(HostCommand::OmronBp { enabled: false }))
        );
        assert_eq!(
            parse_line("OMRON BP 0", T),
            Ok(Some(HostCommand::OmronBp { enabled: false }))
        );
    }

    #[test]
    fn omron_errors() {
        assert!(parse_line("OMRON", T).is_err());
        assert!(parse_line("OMRON TEMP ON", T).is_err());
        assert!(parse_line("OMRON BP", T).is_err());
        assert!(parse_line("OMRON BP MAYBE", T).is_err());
    }

    #[test]
    fn stage_subcommands() {
        assert_eq!(
            parse_line("STAGE NFC", T),
            Ok(Some(HostCommand::Stage(HostStage::Nfc)))
        );
        assert_eq!(
            parse_line("STAGE TEMP", T),
            Ok(Some(HostCommand::Stage(HostStage::Temp)))
        );
        assert_eq!(
            parse_line("STAGE ALCOHOL", T),
            Ok(Some(HostCommand::Stage(HostStage::Alcohol)))
        );
        assert_eq!(
            parse_line("STAGE CARINS", T),
            Ok(Some(HostCommand::Stage(HostStage::Carins)))
        );
        assert_eq!(
            parse_line("STAGE PC", T),
            Ok(Some(HostCommand::Stage(HostStage::Pc)))
        );
        // 小文字でも通る (他コマンドと同じ大文字小文字非依存)
        assert_eq!(
            parse_line("stage temp", T),
            Ok(Some(HostCommand::Stage(HostStage::Temp)))
        );
        assert_eq!(
            parse_line("stage carins", T),
            Ok(Some(HostCommand::Stage(HostStage::Carins)))
        );
    }

    #[test]
    fn stage_errors() {
        assert_eq!(
            parse_line("STAGE", T),
            Err("ERR STAGE: NFC|TEMP|ALCOHOL|CARINS|PC が必要です".into())
        );
        // 結果は RESULT で送る (STAGE RESULT は無い)
        assert!(parse_line("STAGE RESULT", T).is_err());
        assert!(parse_line("STAGE 1", T).is_err());
    }

    #[test]
    fn stage_labels_are_the_wire_values() {
        assert_eq!(HostStage::Nfc.label(), "nfc");
        assert_eq!(HostStage::Temp.label(), "temp");
        assert_eq!(HostStage::Alcohol.label(), "alcohol");
        assert_eq!(HostStage::Carins.label(), "carins");
        assert_eq!(HostStage::Pc.label(), "pc");
    }

    #[test]
    fn gw_errors() {
        assert!(parse_line("GW", T).is_err());
        assert!(parse_line("GW CONNECT", T).is_err());
        assert!(parse_line("GW URL", T).is_err());
        assert!(parse_line("GW URL http://x:9000", T).is_err());
    }

    fn hb(ok: bool, reason: Option<&str>, call: bool) -> Result<Option<HostCommand>, String> {
        hb_grace(ok, reason, call, None)
    }

    fn hb_grace(
        ok: bool,
        reason: Option<&str>,
        call: bool,
        grace: Option<u16>,
    ) -> Result<Option<HostCommand>, String> {
        Ok(Some(HostCommand::Heartbeat {
            ok,
            reason: reason.map(|s| s.to_string()),
            call,
            grace,
        }))
    }

    #[test]
    fn heartbeat_ok_and_ng() {
        assert_eq!(parse_line("HB OK", T), hb(true, None, false));
        // 小文字でも通る (他コマンドと同じ大文字小文字非依存)
        assert_eq!(parse_line("hb ok", T), hb(true, None, false));
        assert_eq!(
            parse_line("HB NG serial", T),
            hb(false, Some("serial"), false)
        );
        // 理由ラベルは任意 — 無くても受ける (cause 側で既定ラベルに落ちる)
        assert_eq!(parse_line("HB NG", T), hb(false, None, false));
    }

    #[test]
    fn heartbeat_call_flag() {
        assert_eq!(parse_line("HB OK call=1", T), hb(true, None, true));
        assert_eq!(parse_line("HB OK call=0", T), hb(true, None, false));
        assert_eq!(
            parse_line("HB NG nfc_bridge call=1", T),
            hb(false, Some("nfc_bridge"), true)
        );
        assert_eq!(
            parse_line("HB NG nfc_bridge call=0", T),
            hb(false, Some("nfc_bridge"), false)
        );
    }

    #[test]
    fn heartbeat_off() {
        assert_eq!(parse_line("HB OFF", T), Ok(Some(HostCommand::HeartbeatOff)));
        assert_eq!(parse_line("hb off", T), Ok(Some(HostCommand::HeartbeatOff)));
        assert!(parse_line("HB OFF call=1", T).is_err());
    }

    #[test]
    fn heartbeat_rejects_bad_tokens() {
        // OK|NG|OFF が要る
        assert!(parse_line("HB", T).is_err());
        assert!(parse_line("HB MAYBE", T).is_err());
        // reason は EVT ALARM cause=ng:<reason> に素通しで出るので厳しく検査する
        assert!(parse_line("HB NG Serial", T).is_err());
        assert!(parse_line("HB NG se-rial", T).is_err());
        assert!(parse_line("HB NG ng:x", T).is_err());
        // call= の値は 0|1 のみ
        assert!(parse_line("HB OK call=yes", T).is_err());
        // 理由は 1 つだけ
        assert!(parse_line("HB NG serial extra", T).is_err());
    }

    #[test]
    fn heartbeat_grace() {
        // 意図した reload の直前にブラウザが送る形 (issue #192)
        assert_eq!(
            parse_line("HB OK grace=45", T),
            hb_grace(true, None, false, Some(45))
        );
        // 境界 (1〜120)
        assert_eq!(
            parse_line("HB OK grace=1", T),
            hb_grace(true, None, false, Some(1))
        );
        assert_eq!(
            parse_line("HB OK grace=120", T),
            hb_grace(true, None, false, Some(120))
        );
        // call= と順不同、reason との組合せも可
        assert_eq!(
            parse_line("HB OK grace=30 call=1", T),
            hb_grace(true, None, true, Some(30))
        );
        assert_eq!(
            parse_line("HB NG nfc_bridge call=0 grace=60", T),
            hb_grace(false, Some("nfc_bridge"), false, Some(60))
        );
        assert_eq!(
            parse_line("HB NG grace=10 serial", T),
            hb_grace(false, Some("serial"), false, Some(10))
        );
    }

    #[test]
    fn heartbeat_rejects_bad_grace() {
        // grace= の値は 1〜120 の整数のみ
        assert_eq!(
            parse_line("HB OK grace=0", T),
            Err("ERR HB: grace= には 1〜120 が必要です".into())
        );
        assert!(parse_line("HB OK grace=121", T).is_err());
        assert!(parse_line("HB OK grace=999", T).is_err());
        assert!(parse_line("HB OK grace=abc", T).is_err());
        assert!(parse_line("HB OK grace=", T).is_err());
        assert!(parse_line("HB OK grace=-5", T).is_err());
    }

    #[test]
    fn hb_reason_validator() {
        assert!(valid_hb_reason("serial"));
        assert!(valid_hb_reason("nfc_bridge2"));
        assert!(!valid_hb_reason(""));
        assert!(!valid_hb_reason("Serial"));
        assert!(!valid_hb_reason("se rial"));
    }

    #[test]
    fn vein_commands() {
        use crate::vein::VeinVoice;
        assert_eq!(
            parse_line("VEIN CAPTURE", T),
            Ok(Some(HostCommand::VeinCapture))
        );
        assert_eq!(
            parse_line("vein capture", T),
            Ok(Some(HostCommand::VeinCapture))
        );
        assert_eq!(
            parse_line("VEIN SAY PLACE", T),
            Ok(Some(HostCommand::VeinSay(VeinVoice::Place)))
        );
        assert_eq!(
            parse_line("VEIN SAY enrolled", T),
            Ok(Some(HostCommand::VeinSay(VeinVoice::Enrolled)))
        );
        assert_eq!(
            parse_line("VEIN SAY", T),
            Err("ERR VEIN: SAY には PLACE|AGAIN|ENROLLED|FAILED が必要です".into())
        );
        assert!(parse_line("VEIN SAY HELLO", T).is_err());
        assert_eq!(
            parse_line("VEIN", T),
            Err("ERR VEIN: CAPTURE|SAY|FINGER?|CANCEL|ENROLL|IDENTIFY|VERIFY|SYNC|SECURITY|AUTO|TEST が必要です".into())
        );
        assert!(parse_line("VEIN ENROLL", T).is_err());
        // 試験用 (モジュール自身の登録と照合)。ID は 2〜9 だけ
        use crate::vein::TestCommand;
        assert_eq!(
            parse_line("VEIN TEST ENROLL 2", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Enroll(2))))
        );
        assert_eq!(
            parse_line("vein test verify 9", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Verify(9))))
        );
        assert_eq!(
            parse_line("VEIN TEST CLEAR 5", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Clear(5))))
        );
        // VERIFY だけ ID 0 (1:N) を通す。CAPACITY は引数なし
        assert_eq!(
            parse_line("VEIN TEST VERIFY 0", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Verify(0))))
        );
        assert_eq!(
            parse_line("VEIN TEST CAPACITY", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Capacity)))
        );
        for (line, id) in [("VEIN TEST VERIFY 10", 10), ("VEIN TEST VERIFY 100", 100)] {
            assert_eq!(parse_line(line, T), Ok(Some(HostCommand::VeinTest(TestCommand::Verify(id)))), "{line}");
        }
        for bad in ["VEIN TEST VERIFY", "VEIN TEST VERIFY 1", "VEIN TEST VERIFY 101", "VEIN TEST VERIFY 00", "VEIN TEST VERIFY 0 2"] {
            assert_eq!(
                parse_line(bad, T),
                Err("ERR VEIN: VERIFY の ID は 0 か 2〜100 の数字だけです".into()),
                "{bad}"
            );
        }
        assert_eq!(
            parse_line("VEIN TEST CAPACITY 2", T),
            Err("ERR VEIN: CAPACITY に引数は要りません".into())
        );
        assert_eq!(
            parse_line("VEIN TEST SYSINFO", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::SysInfo)))
        );
        assert_eq!(
            parse_line("VEIN TEST SYSINFO 1", T),
            Err("ERR VEIN: SYSINFO に引数は要りません".into())
        );
        assert_eq!(parse_line("vein test debug", T), Ok(Some(HostCommand::VeinTest(TestCommand::Debug))));
        for n in 0u8..=4 {
            assert_eq!(
                parse_line(&format!("VEIN TEST BAUD {n}"), T),
                Ok(Some(HostCommand::VeinTest(TestCommand::Baud(n))))
            );
        }
        for bad in ["VEIN TEST BAUD", "VEIN TEST BAUD 5", "VEIN TEST BAUD 04", "VEIN TEST BAUD x", "VEIN TEST BAUD 4 4"] {
            assert_eq!(
                parse_line(bad, T),
                Err("ERR VEIN: BAUD <0〜4> です (0=9600 1=19200 2=38400 3=57600 4=115200)".into()),
                "{bad}"
            );
        }
        assert_eq!(parse_line("VEIN TEST READ 10", T), Ok(Some(HostCommand::VeinTest(TestCommand::Read(10)))));
        assert_eq!(parse_line("VEIN TEST READ 2", T), Ok(Some(HostCommand::VeinTest(TestCommand::Read(2)))));
        for bad in ["VEIN TEST READ", "VEIN TEST READ 1", "VEIN TEST READ 101", "VEIN TEST READ x", "VEIN TEST READ 10 11"] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: READ の ID は 2〜100 の数字だけです".into()), "{bad}");
        }
        assert_eq!(parse_line("VEIN TEST DEBUG 1", T), Err("ERR VEIN: DEBUG に引数は要りません".into()));
        assert_eq!(parse_line("VEIN TEST IMAGE", T), Ok(Some(HostCommand::VeinTest(TestCommand::Image))));
        assert_eq!(
            parse_line("VEIN TEST RAW 1500 ef01FFff", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Raw { wait_ms: 1500, bytes: vec![0xEF, 0x01, 0xFF, 0xFF] })))
        );
        assert_eq!(
            parse_line(&format!("VEIN TEST RAW 0 {}", "00".repeat(192)), T),
            Ok(Some(HostCommand::VeinTest(TestCommand::Raw { wait_ms: 0, bytes: vec![0; 192] })))
        );
        assert_eq!(
            parse_line("vein test rawq ef01", T),
            Ok(Some(HostCommand::VeinTest(TestCommand::RawQueue(vec![0xEF, 0x01]))))
        );
        assert_eq!(parse_line("VEIN TEST RAWGAP 0", T), Ok(Some(HostCommand::VeinTest(TestCommand::RawGap(0)))));
        assert_eq!(parse_line("vein test rawgap 1000", T), Ok(Some(HostCommand::VeinTest(TestCommand::RawGap(1000)))));
        for bad in ["VEIN TEST RAWGAP", "VEIN TEST RAWGAP 1001", "VEIN TEST RAWGAP +5", "VEIN TEST RAWGAP a", "VEIN TEST RAWGAP 1 2"] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: RAWGAP <ms (0〜1000)> です".into()), "{bad}");
        }
        let rawq_long = format!("VEIN TEST RAWQ {}", "00".repeat(193));
        for bad in ["VEIN TEST RAWQ", "VEIN TEST RAWQ 0", "VEIN TEST RAWQ zz", "VEIN TEST RAWQ 00 00", rawq_long.as_str()] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: RAWQ <16 進 (1〜192 バイト)> です".into()), "{bad}");
        }
        let too_long = format!("VEIN TEST RAW 10 {}", "00".repeat(193));
        for bad in ["VEIN TEST RAW", "VEIN TEST RAW 10", "VEIN TEST RAW 30001 00", "VEIN TEST RAW +5 00", "VEIN TEST RAW 10 0", "VEIN TEST RAW 10 zz", "VEIN TEST RAW 10 00 00", too_long.as_str()] {
            assert_eq!(
                parse_line(bad, T),
                Err("ERR VEIN: RAW <待ち ms (0〜30000)> <16 進 (1〜192 バイト)> です".into()),
                "{bad}"
            );
        }
        assert_eq!(parse_line("LED 255 0 16", T), Ok(Some(HostCommand::Led { r: 255, g: 0, b: 16, w: 0 })));
        assert_eq!(parse_line("led 1 2 3 4", T), Ok(Some(HostCommand::Led { r: 1, g: 2, b: 3, w: 4 })));
        for bad in ["LED", "LED 1 2", "LED 1 2 3 4 5", "LED 256 0 0", "LED a 0 0", "LED -1 0 0"] {
            assert_eq!(parse_line(bad, T), Err("ERR LED: LED <赤> <緑> <青> [<白>] (各 0〜255) です".into()), "{bad}");
        }
        assert_eq!(parse_line("VEIN TEST IMAGE 1", T), Err("ERR VEIN: IMAGE に引数は要りません".into()));
        for bad in ["VEIN TEST ENROLL 0", "VEIN TEST CLEAR 0"] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: TEST の ID は 2〜9 の数字だけです".into()), "{bad}");
        }
        for bad in [
            "VEIN TEST",
            "VEIN TEST ENROLL",
            "VEIN TEST ENROLL 1",
            "VEIN TEST ENROLL 10",
            "VEIN TEST VERIFY x",
            "VEIN TEST CLEAR 2 3",
            "VEIN TEST SAY 2",
        ] {
            assert!(parse_line(bad, T).is_err(), "{bad:?}");
        }
        assert_eq!(
            parse_line("VEIN FINGER?", T),
            Ok(Some(HostCommand::VeinFingerQuery))
        );
        assert_eq!(
            parse_line("vein finger?", T),
            Ok(Some(HostCommand::VeinFingerQuery))
        );
        // `?` の無い形は受けない
        assert!(parse_line("VEIN FINGER", T).is_err());
    }

    #[test]
    fn vein_cancel_parse() {
        assert_eq!(
            parse_line("VEIN CANCEL", T),
            Ok(Some(HostCommand::VeinCancel))
        );
        assert_eq!(
            parse_line("vein cancel", T),
            Ok(Some(HostCommand::VeinCancel))
        );
        assert_eq!(
            parse_line("VEIN CANCEL NOW", T),
            Err("ERR VEIN: CANCEL に引数は要りません".into())
        );
    }

    #[test]
    fn hce_value_parse() {
        let value = crate::phone_hce::Value::parse("0123456789abcdef").unwrap();
        for (line, secs) in [
            ("HCE VALUE 0123456789abcdef 1", 1),
            ("hce value 0123456789abcdef 300", 300),
        ] {
            assert_eq!(
                parse_line(line, T),
                Ok(Some(HostCommand::HceValue { value, secs }))
            );
        }
        for bad in [
            "HCE",
            "HCE VALUE",
            "HCE VALUE 0123456789abcdef",
            "HCE VALUE 0123456789abcdef 60 1",
            "HCE OTHER 0123456789abcdef 60",
            // 桁違い・大文字・秒の範囲外
            "HCE VALUE 0123456789abcde 60",
            "HCE VALUE 0123456789abcdef0 60",
            "HCE VALUE 0123456789ABCDEF 60",
            "HCE VALUE 0123456789abcdef 0",
            "HCE VALUE 0123456789abcdef 301",
        ] {
            // 応答に受け取った中身を載せない
            assert_eq!(parse_line(bad, T), Err("ERR HCE VALUE".into()), "{bad}");
        }
    }

    #[test]
    fn hce_value_is_not_in_debug_output() {
        let cmd = parse_line("HCE VALUE 0123456789abcdef 60", T).unwrap().unwrap();
        assert!(!format!("{cmd:?}").contains("0123"));
    }

    #[test]
    fn vein_auto_parse() {
        use crate::vein::Command;
        let ok = |c: Command| Ok(Some(HostCommand::Vein(c)));
        assert_eq!(parse_line("VEIN AUTO ON 1", T), ok(Command::Auto(Some(1))));
        assert_eq!(parse_line("vein auto on 300", T), ok(Command::Auto(Some(300))));
        assert_eq!(parse_line("VEIN AUTO OFF", T), ok(Command::Auto(None)));
        assert_eq!(parse_line("vein auto off", T), ok(Command::Auto(None)));
        for bad in [
            "VEIN AUTO",
            "VEIN AUTO ON",
            "VEIN AUTO ON 0",
            "VEIN AUTO ON 301",
            "VEIN AUTO ON -1",
            "VEIN AUTO ON x",
            "VEIN AUTO ON 70000",
            "VEIN AUTO ON 5 6",
            "VEIN AUTO OFF 5",
            "VEIN AUTO MAYBE",
        ] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: AUTO は ON <1〜300> か OFF です".into()), "{bad:?}");
        }
    }

    #[test]
    fn vein_production_commands_parse() {
        use crate::vein::{Command, WriteCommand, WRITE_LINE_MAX};
        let ok = |c: Command| Ok(Some(HostCommand::Vein(c)));
        assert_eq!(parse_line("VEIN ENROLL 10", T), ok(Command::Enroll(10, crate::vein::ENROLL_TEMPLATES_PRODUCTION)));
        assert_eq!(parse_line("vein enroll 100", T), ok(Command::Enroll(100, crate::vein::ENROLL_TEMPLATES_PRODUCTION)));
        assert_eq!(parse_line("VEIN ENROLL 10 6", T), ok(Command::Enroll(10, 6)));
        assert_eq!(parse_line("VEIN ENROLL 10 1", T), ok(Command::Enroll(10, 1)));
        assert_eq!(parse_line("VEIN IDENTIFY", T), ok(Command::Identify));
        assert_eq!(parse_line("VEIN VERIFY 10", T), ok(Command::Verify(10)));
        assert_eq!(parse_line("vein verify 100", T), ok(Command::Verify(100)));
        for bad in ["VEIN VERIFY", "VEIN VERIFY 9", "VEIN VERIFY 101", "VEIN VERIFY x", "VEIN VERIFY 10 1"] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: VERIFY の ID は 10〜100 の数字だけです".into()), "{bad}");
        }
        assert_eq!(parse_line("VEIN SYNC INFO", T), ok(Command::SyncInfo));
        assert_eq!(parse_line("VEIN SECURITY", T), ok(Command::Security(None)));
        assert_eq!(parse_line("vein security 0", T), ok(Command::Security(Some(0))));
        assert_eq!(parse_line("VEIN SECURITY 2", T), ok(Command::Security(Some(2))));
        for bad in ["VEIN SECURITY 3", "VEIN SECURITY x", "VEIN SECURITY 00", "VEIN SECURITY -1", "VEIN SECURITY 1 2"] {
            assert_eq!(parse_line(bad, T), Err("ERR VEIN: SECURITY は引数なし (読む) か 0〜2 です".into()), "{bad}");
        }
        assert_eq!(parse_line("vein identify", T), ok(Command::Identify));
        assert_eq!(parse_line("VEIN SYNC CLEAR 55", T), ok(Command::SyncClear(55)));
        assert_eq!(
            parse_line("VEIN SYNC READ 42 STUDY", T),
            ok(Command::SyncReadStudy(42))
        );
        assert_eq!(
            parse_line("vein sync read 100 study", T),
            ok(Command::SyncReadStudy(100))
        );
        assert_eq!(parse_line("VEIN SYNC WRITE 13 END", T), ok(Command::SyncWrite(WriteCommand::End { id: 13, study: false })));
        assert_eq!(parse_line("vein sync write 100 end", T), ok(Command::SyncWrite(WriteCommand::End { id: 100, study: false })));
        assert_eq!(
            parse_line("VEIN SYNC WRITE 13 192 DEeD00ff", T),
            ok(Command::SyncWrite(WriteCommand::Chunk { id: 13, offset: 192, data: vec![0xDE, 0xED, 0x00, 0xFF], study: false }))
        );
        // 覚え込みごとの記録: `<id>` の直後に STUDY (大小どちらも)
        assert_eq!(parse_line("VEIN SYNC WRITE 13 STUDY END", T), ok(Command::SyncWrite(WriteCommand::End { id: 13, study: true })));
        assert_eq!(parse_line("vein sync write 100 study end", T), ok(Command::SyncWrite(WriteCommand::End { id: 100, study: true })));
        assert_eq!(
            parse_line("VEIN SYNC WRITE 13 STUDY 16192 DEeD00ff", T),
            ok(Command::SyncWrite(WriteCommand::Chunk { id: 13, offset: 16192, data: vec![0xDE, 0xED, 0x00, 0xFF], study: true }))
        );
        // STUDY 付きの上限の行も console の MAX_LINE (512) に収まる
        let line = format!("VEIN SYNC WRITE 100 STUDY {} {}", 999_999, "ab".repeat(WRITE_LINE_MAX));
        assert!(line.len() < 512);
        assert!(matches!(
            parse_line(&line, T),
            Ok(Some(HostCommand::Vein(Command::SyncWrite(WriteCommand::Chunk { id: 100, offset: 999_999, study: true, .. }))))
        ));
        // 1 行の上限ちょうど (192 バイト = 384 文字) は通り、1 バイト超えると断る。
        // 上限の行 (前置き + 384 文字) は console の MAX_LINE (512) に収まる
        let line = format!("VEIN SYNC WRITE 100 {} {}", 999_999, "ab".repeat(WRITE_LINE_MAX));
        assert!(line.len() < 512);
        assert!(matches!(
            parse_line(&line, T),
            Ok(Some(HostCommand::Vein(Command::SyncWrite(WriteCommand::Chunk { id: 100, offset: 999_999, .. }))))
        ));
        let over = format!("VEIN SYNC WRITE 19 0 {}", "ab".repeat(WRITE_LINE_MAX + 1));
        assert!(parse_line(&over, T).is_err());
        const BAD_ENROLL: &str = "ERR VEIN: ENROLL は <ID 10〜100> [<本数 1〜6>] です";
        for bad in [
            "VEIN ENROLL", "VEIN ENROLL 1", "VEIN ENROLL 2", "VEIN ENROLL 9", "VEIN ENROLL 101", "VEIN ENROLL x",
            "VEIN ENROLL 10 11", "VEIN ENROLL 10 0", "VEIN ENROLL 10 7", "VEIN ENROLL 10 06", "VEIN ENROLL 10 x", "VEIN ENROLL 10 4 4",
        ] {
            assert_eq!(parse_line(bad, T), Err(BAD_ENROLL.into()), "{bad}");
        }
        assert_eq!(parse_line("VEIN IDENTIFY 2", T), Err("ERR VEIN: IDENTIFY は引数なしか KEEP [ALL|LATE] です".into()));
        assert_eq!(parse_line("VEIN IDENTIFY KEEP", T), ok(Command::IdentifyKeep));
        assert_eq!(parse_line("vein identify keep", T), ok(Command::IdentifyKeep));
        assert_eq!(parse_line("VEIN IDENTIFY KEEP all", T), ok(Command::IdentifyKeepAll));
        assert!(parse_line("VEIN IDENTIFY KEEP ALL 1", T).is_err());
        assert_eq!(parse_line("VEIN IDENTIFY KEEP LATE", T), ok(Command::IdentifyKeepLate));
        assert_eq!(parse_line("vein identify keep late", T), ok(Command::IdentifyKeepLate));
        assert!(parse_line("VEIN IDENTIFY KEEP LATE 1", T).is_err());
        assert_eq!(parse_line("VEIN IDENTIFY KEEP 1", T), Err("ERR VEIN: IDENTIFY は引数なしか KEEP [ALL|LATE] です".into()));
        const BAD_SYNC: &str = "ERR VEIN: SYNC は WRITE <id> [STUDY] <offset> <hex> / WRITE <id> [STUDY] END / CLEAR <id> / INFO / READ <id> STUDY です (ID は 10〜100、hex は 192 バイトまで)";
        for bad in [
            "VEIN SYNC",
            "VEIN SYNC FOO 10",
            "VEIN SYNC INFO 1",
            "VEIN SYNC CLEAR",
            "VEIN SYNC CLEAR 9",
            "VEIN SYNC CLEAR 101",
            "VEIN SYNC CLEAR 10 11",
            "VEIN SYNC READ",
            "VEIN SYNC READ 42",
            "VEIN SYNC READ 9 STUDY",
            "VEIN SYNC READ 101 STUDY",
            "VEIN SYNC READ 42 FOO",
            "VEIN SYNC READ 42 STUDY 1",
            "VEIN SYNC WRITE",
            "VEIN SYNC WRITE 13",
            "VEIN SYNC WRITE 13 5",
            "VEIN SYNC WRITE 9 END",
            "VEIN SYNC WRITE 101 0 ab",
            "VEIN SYNC WRITE 13 0 ab cd",
            "VEIN SYNC WRITE 13 x ab",
            "VEIN SYNC WRITE 13 +1 ab",
            "VEIN SYNC WRITE 13 99999999999999999999999999 ab",
            "VEIN SYNC WRITE 13 0 abc",
            "VEIN SYNC WRITE 13 STUDY",
            "VEIN SYNC WRITE 9 STUDY END",
            "VEIN SYNC WRITE 13 STUDY 0",
            "VEIN SYNC WRITE 13 STUDY STUDY END",
            "VEIN SYNC WRITE 13 STUDY 0 ab cd",
            "VEIN SYNC WRITE 13 STUDY x ab",
            "VEIN SYNC WRITE 13 END STUDY",
            "VEIN SYNC WRITE 13 0 STUDY ab",
            "VEIN SYNC WRITE 13 0 zz",
            "VEIN SYNC WRITE 13 0 +f",
        ] {
            assert_eq!(parse_line(bad, T), Err(BAD_SYNC.into()), "{bad:?}");
        }
        // 外した試験の口は通らない
        for gone in ["VEIN TEST INFO 2", "VEIN TEST COPY 2 3", "VEIN TEST REBUILD 2 3", "VEIN TEST WRITE 3 END"] {
            assert_eq!(
                parse_line(gone, T),
                Err("ERR VEIN: TEST には ENROLL|VERIFY|CLEAR|CAPACITY|SYSINFO|IMAGE|DEBUG|RAW|RAWQ|RAWGAP|BAUD が必要です".into()),
                "{gone}"
            );
        }
    }

    #[test]
    fn vein_sync_errors_never_echo_the_input() {
        // 受け取った hex をエラー行に含めない (ログに生体データを残さない)
        for bad in [
            "VEIN SYNC WRITE 13 0 deedXXdeed",
            "VEIN SYNC WRITE 13 x deedcafe",
            "VEIN SYNC WRITE 13 77 deedcafe extra",
            "VEIN SYNC WRITE 101 0 deedcafe",
        ] {
            let err = parse_line(bad, T).unwrap_err();
            assert!(!err.to_ascii_lowercase().contains("cafe"), "{err}");
            assert!(!err.to_ascii_lowercase().contains("deed"), "{err}");
        }
        // Debug も大きさだけ
        let cmd = parse_line("VEIN SYNC WRITE 13 0 deedcafe", T).unwrap().unwrap();
        assert_eq!(format!("{cmd:?}"), "Vein(SyncWrite(Chunk(id=13, offset=0, len=4)))");
    }

    #[test]
    fn decode_hex_rejects_empty_odd_and_non_hex() {
        assert_eq!(decode_hex(""), None);
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("0g"), None);
        assert_eq!(decode_hex("aBff"), Some(vec![0xAB, 0xFF]));
    }

    #[test]
    fn crash_test_parses_abort_and_fault() {
        assert_eq!(parse_crash_test("CRASH TEST abort"), Some(Ok(CrashTest::Abort)));
        assert_eq!(parse_crash_test("CRASH TEST fault"), Some(Ok(CrashTest::Fault)));
        assert_eq!(
            parse_crash_test("  crash   test   ABORT  "),
            Some(Ok(CrashTest::Abort))
        );
    }

    #[test]
    fn crash_test_rejects_other_arguments() {
        let err = Some(Err("ERR CRASH TEST"));
        assert_eq!(parse_crash_test("CRASH"), err);
        assert_eq!(parse_crash_test("CRASH TEST"), err);
        assert_eq!(parse_crash_test("CRASH TEST wdt"), err);
        assert_eq!(parse_crash_test("CRASH abort"), err);
        assert_eq!(parse_crash_test("CRASH TEST abort now"), err);
    }

    #[test]
    fn crash_test_ignores_other_lines() {
        assert_eq!(parse_crash_test(""), None);
        assert_eq!(parse_crash_test("   "), None);
        assert_eq!(parse_crash_test("PING"), None);
        assert_eq!(parse_crash_test("CRASHTEST abort"), None);
        // この口を通らない機種・ビルドは今までどおり「不明なコマンド」
        assert_eq!(
            parse_line("CRASH TEST abort", T),
            Err("ERR 不明なコマンド: CRASH".to_string())
        );
    }
}
