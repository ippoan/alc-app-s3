//! 指静脈モジュール (Waveshare Finger Vein Scanner Module、XG 系) の UART
//! プロトコル — **純粋部分** (ippoan/vein-match#20)。
//!
//! Vein Station (Atom VoiceS3R + `atoms3-timecard` の `vein` feature) が
//! モジュールから特徴量を取り出し、`VEIN CHARA <hex>` 行でホスト (alc-app の
//! Web Serial) へ渡すための手順。UART の読み書きは [`Port`] の向こう
//! (`alc-hub-drivers::vein`) にあり、ここはパケットの組み立て・検査と
//! 「接続 → 作業用 ID に 1 回登録 → 登録データの分割読み出し → 作業用 ID を消す」の
//! 進め方だけを持つ (ホストで `cargo test`)。
//!
//! # 出典と実機 (2026-10-07、Waveshare Finger Vein Scanner Module (A)、名乗りは `WS-FVS10`)
//!
//! 仕様書 Communication Protocol Ver 2.3 (§1.2 パケット・§1.2.6 分割読み出し・
//! §2.2.1 接続・§2.2.15 削除・§2.2.20 登録・§2.2.26 登録データ読み出し・付録のエラーコード)。
//! 実機で確かめたこと (ippoan/vein-base#105):
//!
//! - **GET_CHARA (0x28) は非対応** (`01 10` = XG_ERR_NO_SUPPORT)。仕様書には UART でも
//!   使えるとあるが、この機種では使えない。そのため特徴量は「作業用 ID ([`SCRATCH_ID`]) へ
//!   1 回だけ登録 → READ_ENROLL (0x22) で大きさ → READ_DATA の種別 0x22 で読む」で取る
//!   (旧経路の `VEIN CAPTURE`。照合はサーバー)
//! - **READ_DATA の応答は「生データ + 2 バイトの和」だけ**で、応答パケットを前に挟まない
//! - **大きさは `bData[1] + bData[2] * 256`** (実機で 0x1FDC = 8156 バイト。先頭は `DE ED DE ED`)
//! - 登録中は「置いて」(0x20) と「離して」(0x21) の途中経過が届く。間は最大 5 秒で、
//!   置かれなければ `01 0B` (XG_ERR_TIME_OUT)
//! - 読めた登録データは 1:N 用のテンプレート (先頭 `DE ED DE ED`、AES の包み) で、
//!   ホスト (alc-vein-worker) が受けるのはその中の **0xBDBD の特徴量 (0x448 バイト) 1 件**。
//!   そのため送る前に [`extract_chara`] で取り出し、`VEIN CHARA` には 0x448 バイト
//!   (2192 文字) だけを載せる (ippoan/vein-base#109)。取り出しは vein-match-search の
//!   `template_to_charas` をそのまま使い、ここでは書き直さない
//!
//! # 照合をモジュールで行う本番の口 (ippoan/alc-app#436 の M-b)
//!
//! 新経路では照合をモジュール自身の 1:N (VERIFY 0) に任せ、モジュールの ID 10〜100 に
//! 乗務員の記録を置く ([`Command`] / [`run`])。`VEIN ENROLL` は登録の直後に置き直して照合し、
//! 全部当たったときだけ記録全体 (READ_ENROLL の全体) を `VEIN RECORD` 行で返す
//! (登録は 1 回ごとに当たり外れがあるため)。サーバーはその記録を保存し、ほかの端末へは
//! `VEIN SYNC WRITE` で書き戻す。ID と乗務員の対応はホスト (画面) が持つ。
//! モジュールが照合で当たるたびに枠へ足した覚え込み (学習記録) は `VEIN SYNC READ <id> STUDY` で
//! 記録ごと読み出せる ([`sync_read_study`]、ippoan/alc-app#817)
//!
//! # 指の見張り (ippoan/alc-app#436)
//!
//! 画面が指を置いたら照合を始められるよう、ファームが [`CMD_FINGER_STATE`] (0x10) で指の有無を
//! 見張る ([`FingerWatch`])。**番号と応答の読み方 (`bData[1]` = 1 なら有る、0 なら無い) は推測**
//! — 仕様書の本文が repo に無く、WS-FVS10 で通るかは実機でしか分からない
//! (`VEIN FINGER?` で確かめる)。非対応と決めるのは `01 10` の応答だけで、時間切れ・壊れた応答・
//! 他のエラーコード・想定外のデータは一時的な失敗として見張りを続ける
//!
//! # パケット (24 バイト、§1.2.2)
//!
//! ```text
//! BB AA | addr | cmd | encode | len | data[16] | sum(LE, 先頭 22 バイトの和の下位 16 bit)
//! ```

/// パケット識別子 (`0xAABB` の LE。**BB を先に送る**)
pub const PREFIX: [u8; 2] = [0xBB, 0xAA];
/// パケット長 (識別子 2 + addr/cmd/encode/len 4 + data 16 + 和 2)
pub const PACKET_LEN: usize = 24;
/// パケットのデータ部の長さ
pub const DATA_LEN: usize = 16;

/// 接続 (パスワード。**これ以外のコマンドは接続後でないと使えない**、§2.2.1)
pub const CMD_CONNECTION: u8 = 0x01;
/// 分割読み出し (§1.2.6)
pub const CMD_READ_DATA: u8 = 0x20;
/// 撮像して特徴量を作る (§2.2.28)。**WS-FVS10 は非対応** (冒頭 doc)。送らない
pub const CMD_GET_CHARA: u8 = 0x28;
/// 指定 ID の登録データを消す (§2.2.15)
pub const CMD_CLEAR_ENROLL: u8 = 0x11;
/// 指定 ID に登録する (§2.2.20)。完了まで途中経過が続けて届く
pub const CMD_ENROLL: u8 = 0x16;
/// 指定 ID の登録データの大きさを返す。中身は READ_DATA の種別 0x22 で読む (§2.2.26)
pub const CMD_READ_ENROLL: u8 = 0x22;
/// 書き込み (WRITE_DATA、§2.2.25)。種別は [`CMD_WRITE_ENROLL`] (§2.2.25 の表)。
/// 同期の書き込み (`VEIN SYNC WRITE`) だけが使う
pub const CMD_WRITE_DATA: u8 = 0x21;
/// 指定 ID の登録データを書く前の確認 (WRITE_ENROLL、§2.2.27。ID と大きさを渡す)
pub const CMD_WRITE_ENROLL: u8 = 0x23;
/// 登録ユーザー数と上限 (GET_ENROLL_INFO、§2.2.18。送る `bData` は無し)。
/// 試験用 (`VEIN TEST CAPACITY`) だけが使う
pub const CMD_GET_ENROLL_INFO: u8 = 0x14;

/// モジュールの動作記録 (文字) の大きさを返す (GET_DEBUG)。中身は READ_DATA の種別 `0x26` で読む。
/// 照合のたびに `Match.User:` / `->A:` / `PS_Search OK:` / `USER:` の行が残る ([`parse_match_log`])。
/// **仕様書に節は無いが、`VEIN TEST RAW` で実機に通じることを確かめてある** (ippoan/alc-app#436)。
/// 応答の読み方は READ_ENROLL と同じ形 (`bData[1] + bData[2] * 256` が大きさ) と**推測**している。
/// 照合の直後に 1 回だけ使う ([`read_match_log`])
pub const CMD_GET_DEBUG: u8 = 0x26;
/// 動作記録の大きさの上限 (実機は 4096 バイト)。これを超える大きさは応答の破損とみなす
pub const DEBUG_LOG_MAX: usize = 4096;
/// 動作記録を読む 1 回の待ち (ミリ秒)。点数は付け足しなので、返らなければ短く諦める
pub const DEBUG_READ_MS: u32 = 300;

/// モジュールの設定を読む (GET_SYSTEM_INFO、送る `bData` は無し)。試験用 (`VEIN TEST SYSINFO`) だけが使う。
/// **番号と応答の並びは推測** — 仕様書の本文が repo に無い。XG 系では版・機器番号・照合の厳しさ (安全レベル) などの
/// 設定値が応答のデータ部に並ぶのが通例なので、データ部をそのまま返して実機で読む (ippoan/alc-app#436)
pub const CMD_GET_SYSTEM_INFO: u8 = 0x03;
/// GET_SYSTEM_INFO の応答のデータ部で、安全レベル (照合の厳しさ) が入る位置 (§2.2.3 の `bData[5]`)
pub const SYSINFO_SECURITY_AT: usize = 5;
/// 照合の厳しさ (安全レベル) を書く (XG_CMD_SET_SECURITYLEVEL、§2.2.7。`bData[0]` = レベル)。
/// 0 が最も緩く (本人を落とす率 0.001%・他人を通す率 0.001%)、2 が最も厳しい (0.05%・0.0001%)。
/// 動作記録の `USER:<id>, th[s0, s1, s2]` はレベル 0〜2 の閾値と見られる (実機の合否が s1 と合う = 既定は 1)
pub const CMD_SET_SECURITY_LEVEL: u8 = 0x07;
/// 重複登録の検査 (0 / 1) を書く (§2.2.10)。`VEIN IDENTIFY KEEP` が撮る間だけ切る
pub const CMD_SET_DUP_CHECK: u8 = 0x09;
/// GET_SYSTEM_INFO の応答で重複登録の検査 (0 / 1) が入る位置 (§2.2.3 の `bData[7]`)
pub const SYSINFO_DUP_CHECK_AT: usize = 7;
/// UART の速度を番号 (0〜4、[`BAUD_RATES`]) で書く (§2.2.6)。応答は今の速度で返り、以後は新しい速度で話す
pub const CMD_SET_BAUDRATE: u8 = 0x06;
/// [`CMD_SET_BAUDRATE`] の番号と速度 (bps) の対応 (§2.2.3 の `bData[4]`)
pub const BAUD_RATES: [u32; 5] = [9_600, 19_200, 38_400, 57_600, 115_200];
/// 書いてよい安全レベルの上限 (仕様書の API 例が 0, 1, 2)
pub const SECURITY_LEVEL_MAX: u8 = 2;

/// 撮影して生画像の幅と高さを返す (READ_IMAGE、仕様書の表に無い。送る `bData` は 6 バイトの 0)。
/// 画像そのものは READ_DATA の種別 `0x24` で読む。320×240・8bit グレースケールのはず。
/// **DLL の解析 (vein-match `docs/research/waveshare-finger-vein.md` §3) からの推測で、この機種の
/// 実機で通るかは未確認**。試験用 (`VEIN TEST IMAGE`) だけが使う (ippoan/alc-app#436)
pub const CMD_READ_IMAGE: u8 = 0x24;
/// 生画像の大きさの上限 (幅 × 高さ)。320×240 = 76,800 に余裕を持たせる
pub const IMAGE_MAX: usize = 0x20000;

/// 照合する (§2.2.21)。`bData[0..4]` = ID LE。**ID が 1 以上なら 1:1、`0` なら 1:N** で、
/// 1:N の成功時は応答の `bData[1..5]` (LE) が当たった ID。途中経過 (置いて / 離して) は
/// ENROLL と同じく届く。2026-10-21 の実機 (0.1.5) で 1:1・1:N とも通り、不一致は `01 0C`
/// ([`XG_ERR_VERIFY`])。非対応は `01 10`
pub const CMD_VERIFY: u8 = 0x17;

/// 指の状態の問い合わせ (XG 系の「指の状態」)。**番号は推測 (0x10) — 仕様書の本文が repo に無く、
/// WS-FVS10 で通るかは実機でしか分からない**。`VEIN FINGER?` で確かめる ([`finger_state`])
pub const CMD_FINGER_STATE: u8 = 0x10;
/// コマンド非対応 (`XG_ERR_NO_SUPPORT`、`bData[1]`)。GET_CHARA で実機確認済みの応答
pub const XG_ERR_NO_SUPPORT: u8 = 0x10;

/// 特徴量を取り出すために 1 回だけ登録する作業用の ID。読み取りの前後で消す
pub const SCRATCH_ID: u32 = 1;
/// 1 回の登録で撮るテンプレートの数 (`bData[5]`)。読み取り 1 回 = 撮像 1 回
pub const ENROLL_TEMPLATES: u8 = 1;
/// 本番の登録 (`VEIN ENROLL`) で撮るテンプレートの数。1 本だと、登録したときと置き方が少し変わったり
/// 別の端末のモジュールだったりすると照合の最初のふるいで落ちていた。3 本 (メーカーの試験ソフトと同じ)
/// で別の端末の記録が 1:1 で 2/4 通るようになったので、4 本を試す。仕様書は「最大 3 本」と書くが、
/// この機種 (XG-NV7S、1 人 6 本まで) は 4 本・6 本の登録を受け付けた (ippoan/alc-app#436)
pub const ENROLL_TEMPLATES_PRODUCTION: u8 = 4;
/// `VEIN ENROLL <id> <本数>` で選べる本数の上限 (この機種の 1 人あたりの枠。記録は本数によらず 8156 バイト)
pub const ENROLL_TEMPLATES_MAX: u8 = 6;
/// ENROLL でモジュールに渡す撮り直しの回数 (`bData[10]`)。**端末は撮り直しを待たない** — 最初の撮り直しで
/// 命令を失敗にし、モジュールの残りの応答は黙って読み捨てる ([`send_and_await_final`]。2026-12-13、Refs #390)。
/// ここを 0 にすると読み捨てが短くなるはずだが、0 をモジュールが「撮り直さない」と読むか (既定値・引数の誤りと
/// 読まないか) は実機で確かめていないので、本番で受け付けられている 2 のまま。本番 (2026-12-13) では 2 を渡しても
/// 5 回撮り直したので、モジュールの上限としては当てにしない
pub const ENROLL_RETRIES: u8 = 2;

/// 試験用コマンド (`VEIN TEST …`) が使える ID の範囲。**1 は読み取りの作業用 ([`SCRATCH_ID`])
/// で毎回消されるので使わない**
pub const TEST_ID_MIN: u32 = 2;
pub const TEST_ID_MAX: u32 = 9;
/// 本番の口 (`VEIN ENROLL` / `VEIN SYNC …`) が使う ID の範囲。モジュールの上限は 100 人
/// (2026-10-21 実機の GET_ENROLL_INFO)。1 は作業用 ([`SCRATCH_ID`])、2〜9 は試験用
/// ([`TEST_ID_MIN`]〜[`TEST_ID_MAX`]。確認タブの試験が本番の登録を上書きしないよう重ねない)
pub const MODULE_ID_MIN: u32 = 10;
pub const MODULE_ID_MAX: u32 = 100;
/// 本番の登録で置く回数の合計 (= 撮影の本数。登録の後の確認の照合はしない — 仕様は「最初の登録は
/// 4 回置く」)。`EVT VEIN PLACE <n> <合計>` の合計
pub const ENROLL_PLACEMENTS: u8 = ENROLL_TEMPLATES_PRODUCTION;
/// `VEIN RECORD` 1 行に載せる記録のバイト数 (16 進で 2048 文字)。最長の行
/// (`VEIN RECORD 100 7168 ` + 2048 文字 = 2069 文字) が、実機で通っている `VEIN CHARA`
/// (2203 文字) より短くなる大きさ
pub const RECORD_LINE_MAX: usize = 1024;
/// `VEIN TEST VERIFY` の応答で流す `DATA` の上限 (バイト)。特徴量のような大きなデータを
/// 流さないために先頭だけで切る
pub const VERIFY_DATA_MAX: usize = 32;

/// 工場出荷時の接続パスワード ("0" × 8、§2.2.1)
pub const DEFAULT_PASSWORD: &[u8; 8] = b"00000000";

/// 成功
pub const XG_ERR_SUCCESS: u8 = 0x00;
/// 失敗 (`bData[1]` が理由のエラーコード)
pub const XG_ERR_FAIL: u8 = 0x01;
/// 指の入力待ちがモジュール側で時間切れ
pub const XG_ERR_TIME_OUT: u8 = 0x0B;
/// 照合の不一致 (`XG_ERR_VERIFY`、VERIFY の `bData[1]`)
pub const XG_ERR_VERIFY: u8 = 0x0C;
/// 登録中、撮れた指が前の撮像と違う。モジュールは撮り直す (§2.2.20 の例) が、端末は待たずに失敗にする
pub const XG_ERR_NO_SAME_FINGER: u8 = 0x09;
/// 登録中、静脈が撮れなかった (置き方が浅い等)。モジュールは撮り直す (§2.2.20 の例: `bData[1]` が 0x11 / 0x09 の
/// ときは次の応答が続く。2026-10-07 実機で発生) が、端末は待たずに失敗にする ([`send_and_await_final`])
pub const XG_ERR_NO_VEIN: u8 = 0x11;
/// 「指を置いて」の途中経過 (登録中に届く)
pub const XG_INPUT_FINGER: u8 = 0x20;
/// 「指を離して」の途中経過 (登録中に届く)
pub const XG_RELEASE_FINGER: u8 = 0x21;

/// READ_DATA の 1 回の上限 (**UART は 512 バイト**。USB は 4096、§1.2.6)
pub const UART_DATA_PACKET_MAX: usize = 512;
/// 特徴量 (登録データ) として受け取る大きさの上限。実機の登録データは 0x1FDC (8156) バイト
/// (2026-10-07) なので 8KB とする — これを超える値は応答の破損とみなす
pub const CHARA_MAX: usize = 0x2000;
/// 覚え込み (学習記録) ごと読む READ_ENROLL ([`read_enroll_study`]) の 5 バイト目。PC 用 DLL の
/// `FV_ReadDevTemp(h, id, "STUDY")` → `XG_ReadDevEnrollData` と同じ (2026-12-07 実機)
pub const READ_ENROLL_STUDY: u8 = 0x99;
/// 覚え込みごとの読み出しで受ける大きさの上限。実機は覚えがある枠で 16252 (0x3F7C)、
/// 無い枠で 8156 バイト (2026-12-07)。書き込み側の上限 [`CHARA_MAX`] とは別に持つ
pub const STUDY_READ_MAX: usize = 0x4000;
/// 覚え込みごと書き戻す (`VEIN SYNC WRITE <id> STUDY …`) ときの下限。登録 0x1FA8 + 覚え 0x1FA8 の
/// 2 つぶん (実機の覚えがある枠は 16252 バイト)。上限は [`STUDY_READ_MAX`]
pub const STUDY_WRITE_MIN: usize = 0x1FA8 * 2;
/// ホストへ送る特徴量 (0xBDBD の構造体) の大きさ = 0x448 バイト。登録データ
/// ([`CHARA_MAX`] まで) から [`extract_chara`] で取り出す
pub const CHARA_LEN: usize = vein_match::REC_LEN;

/// パケットのデータ部 (`bDataLen` 以降の 16 バイト) を足し合わせる和 (§1.2.3)。
/// 下位 16 bit だけを使う
pub fn checksum(bytes: &[u8]) -> u16 {
    bytes
        .iter()
        .fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)))
}

/// コマンドパケットを組み立てる (アドレス 0 = 単体接続、encode 0)。
///
/// `data` は 16 バイトまで (超えた分は捨てる)。`bDataLen` は実際に載せた長さ
pub fn command(cmd: u8, data: &[u8]) -> [u8; PACKET_LEN] {
    let len = data.len().min(DATA_LEN);
    let mut p = [0u8; PACKET_LEN];
    p[..2].copy_from_slice(&PREFIX);
    p[3] = cmd;
    p[5] = len as u8;
    p[6..6 + len].copy_from_slice(&data[..len]);
    let sum = checksum(&p[..PACKET_LEN - 2]);
    p[PACKET_LEN - 2..].copy_from_slice(&sum.to_le_bytes());
    p
}

/// `VEIN SYNC WRITE` 1 行で受ける登録データの最大バイト数 (hex で 384 文字。
/// console の 1 行は 512 バイトで切れるので、前置きを含めて収まる大きさ)
pub const WRITE_LINE_MAX: usize = 192;

/// 登録データの先頭 (`DE ED DE ED`)。書き込む前に確かめる
pub const TEMPLATE_MAGIC: [u8; 4] = [0xDE, 0xED, 0xDE, 0xED];

/// READ_DATA / WRITE_DATA の要求 (§1.2.6 / §2.2.25): `cmd` = [`CMD_READ_DATA`] か
/// [`CMD_WRITE_DATA`]、`bData[0]` = 種別、`[1..4]` = オフセット、`[5..8]` = 大きさ (どちらも LE)。
/// WRITE_DATA はこの後ろに本体と和が続く
pub fn read_data_request(cmd: u8, kind: u8, offset: u32, size: u32) -> [u8; PACKET_LEN] {
    let mut d = [0u8; 9];
    d[0] = kind;
    d[1..5].copy_from_slice(&offset.to_le_bytes());
    d[5..9].copy_from_slice(&size.to_le_bytes());
    command(cmd, &d)
}

/// 応答パケット (識別子と和を確かめたもの)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub cmd: u8,
    pub data: [u8; DATA_LEN],
}

/// パケットとして読めなかった理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketError {
    /// 識別子 (`BB AA`) が違う
    Prefix,
    /// 和が合わない
    Checksum,
}

/// 24 バイトを応答パケットとして検査する
pub fn parse_packet(raw: &[u8; PACKET_LEN]) -> Result<Packet, PacketError> {
    if raw[..2] != PREFIX {
        return Err(PacketError::Prefix);
    }
    let want = u16::from_le_bytes([raw[PACKET_LEN - 2], raw[PACKET_LEN - 1]]);
    if checksum(&raw[..PACKET_LEN - 2]) != want {
        return Err(PacketError::Checksum);
    }
    let mut data = [0u8; DATA_LEN];
    data.copy_from_slice(&raw[6..6 + DATA_LEN]);
    Ok(Packet { cmd: raw[3], data })
}

/// READ_DATA で届いた 1 塊 (`size` バイト + 2 バイトの和 LE) を検査し、
/// データ部を返す。和は §1.2.6 のサンプルどおりデータ部だけの和
pub fn verify_chunk(buf: &[u8], size: usize) -> Option<&[u8]> {
    if buf.len() < size + 2 {
        return None;
    }
    let want = u16::from_le_bytes([buf[size], buf[size + 1]]);
    (checksum(&buf[..size]) == want).then_some(&buf[..size])
}

/// `total` バイトを UART の上限 ([`UART_DATA_PACKET_MAX`]) ずつに分けた
/// `(offset, size)` の列 (§1.2.6 の `ReadData` と同じ割り方)
pub fn chunks(total: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..total)
        .step_by(UART_DATA_PACKET_MAX)
        .map(move |off| (off, (total - off).min(UART_DATA_PACKET_MAX)))
}

/// 登録中の途中経過。端末はこれに合わせて合図を鳴らす (`alc-hub-drivers::vein`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    /// 「指を置いて」(`XG_INPUT_FINGER`)
    Place,
    /// 「指を離して」(`XG_RELEASE_FINGER`) = 撮れた
    Release,
    /// 撮れなかった / 違う指だった (`01 11` / `01 09`)。その命令は失敗で終わる (撮り直しは待たない)。
    /// 1 回の命令で多くて 1 回。中身はそのエラーコード
    Retry(u8),
    /// `VEIN ENROLL` で置き直してもらう。中身は何回目に置くか (撮影からの通し番号): 撮影の 2 枚目以降は
    /// モジュールが次の指を待ち始めたとき、撮影
    /// [`ENROLL_TEMPLATES_PRODUCTION`] 回なら 2 からその数まで
    Replace(u8),
}

/// ENROLL 中に届いた応答の意味 (§2.2.20)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollReply {
    /// 登録できた
    Done,
    /// 途中経過。次の応答を待つ
    Prompt(Prompt),
    /// 失敗。`bData[1]` のエラーコード
    Failed(u8),
    /// 知らない `bData[0]`
    Unknown(u8),
}

/// ENROLL の応答を読む
pub fn enroll_reply(p: &Packet) -> EnrollReply {
    match p.data[0] {
        XG_ERR_SUCCESS => EnrollReply::Done,
        XG_ERR_FAIL if matches!(p.data[1], XG_ERR_NO_VEIN | XG_ERR_NO_SAME_FINGER) => {
            EnrollReply::Prompt(Prompt::Retry(p.data[1]))
        }
        XG_ERR_FAIL => EnrollReply::Failed(p.data[1]),
        XG_INPUT_FINGER => EnrollReply::Prompt(Prompt::Place),
        XG_RELEASE_FINGER => EnrollReply::Prompt(Prompt::Release),
        other => EnrollReply::Unknown(other),
    }
}

/// 読み取りの失敗。ホストへは `ERR VEIN <reason>` で返す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VeinError {
    /// 接続コマンドに応答が無い (モジュールが居ない・配線違い・電源なし)
    NoModule,
    /// 応答が途中で途絶えた (端末側の待ち時間切れ)
    Timeout,
    /// 指が置かれないままモジュールが待ちを打ち切った (`XG_ERR_TIME_OUT`)
    NoFinger,
    /// 応答が壊れている (識別子・和・大きさ・読み直しの上限)
    ReadFail,
    /// コマンド非対応 (`01 10`)。VERIFY・指の状態で、この機種では通らないと分かった
    Unsupported,
    /// `VEIN SYNC WRITE`: offset が続いていない・組み立て中のものが無い・ID が違う
    WriteSeq,
    /// `VEIN SYNC WRITE`: 合計が [`CHARA_MAX`] (STUDY は [`STUDY_READ_MAX`]) を超える
    WriteTooBig,
    /// `VEIN SYNC WRITE <id> STUDY END`: 合計が [`STUDY_WRITE_MIN`] に足りない
    WriteTooSmall,
    /// `VEIN SYNC WRITE`: 先頭が [`TEMPLATE_MAGIC`] でない
    WriteHeader,
    /// モジュールが返したその他のエラーコード
    Rc(u8),
    /// `VEIN CANCEL` で照合を打ち切った ([`IdentifyGate`])。指を待つ間か VERIFY を送る前なら即座に、
    /// VERIFY を送った後ならモジュールの結果を受けてから (モジュールに止める命令は無い)
    Canceled,
}

impl VeinError {
    /// `ERR VEIN <reason>` の reason
    pub fn reason(self) -> String {
        match self {
            Self::NoModule => "NO_MODULE".into(),
            Self::Timeout => "TIMEOUT".into(),
            Self::NoFinger => "NO_FINGER".into(),
            Self::ReadFail => "READ_FAIL".into(),
            Self::Unsupported => "UNSUPPORTED".into(),
            Self::WriteSeq => "WRITE_SEQ".into(),
            Self::WriteTooBig => "WRITE_TOO_BIG".into(),
            Self::WriteTooSmall => "WRITE_TOO_SMALL".into(),
            Self::WriteHeader => "WRITE_HEADER".into(),
            Self::Rc(c) => format!("RC={c:02X}"),
            Self::Canceled => "CANCELED".into(),
        }
    }
}

/// UART の向こう側。実装は `alc-hub-drivers::vein` (テストでは台本どおりに返す偽物)
pub trait Port {
    /// 送る。全部送れなければ false
    fn send(&mut self, bytes: &[u8]) -> bool;
    /// 受信済みで読んでいないバイトを捨てる (前の応答の残りで同期を外さない)
    fn discard_input(&mut self);
    /// 最大 `timeout_ms` 待ち、届いた分を `buf` に読む。読めたバイト数 (0 = 時間切れ)
    fn recv(&mut self, buf: &mut [u8], timeout_ms: u32) -> usize;
    /// `ms` だけ待つ (指が離れるのを見る間隔。UART には触らない)
    fn pause(&mut self, ms: u32);
    /// 端末の側の UART の速度を `bps` に替える ([`find_baud`] / [`switch_baud`])。既定は何もしない (速度を持たない口)
    fn set_baud(&mut self, _bps: u32) {}
    /// `VEIN CANCEL` で照合の打ち切りを求められているか ([`IdentifyGate::is_canceled`])。
    /// 指を待つ間 ([`settle_finger`]) と VERIFY の前後で見る。既定は false (取り消しを持たない口)
    fn canceled(&self) -> bool {
        false
    }
}

/// 照合 (`VEIN IDENTIFY` 系・`VEIN VERIFY`・`VEIN AUTO` の照合) の状態。vein スレッドと console で共有する
/// (Refs yhonda-ohishi-alc/alc-app#676)。`VEIN CANCEL` は読み取りスレッドの列に積まない — 積むと照合が終わるまで
/// 列に残って効かない。console が [`IdentifyGate::cancel`] で直接印を立て、照合の手順が [`Port::canceled`] で見る。
///
/// 待機 → (begin) → 照合中 → (cancel) → 取消要求 → (end) → 待機。照合を始めるたびに印を下ろし、照合が
/// 走っていないときの `cancel` は印を立てない (次の照合を巻き添えにしない)。1 つの値で持つので「照合が
/// 終わった直後に印が立って残る」競合が無い
#[derive(Debug, Default)]
pub struct IdentifyGate(core::sync::atomic::AtomicU8);

/// [`IdentifyGate::cancel`] の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// 照合が走っていた。印を立てた (応答はその照合が `ERR VEIN CANCELED` で返す)
    Requested,
    /// すでに印が立っている (同じく応答は照合の側)
    AlreadyRequested,
    /// 照合が走っていない。印は立てない ([`CANCEL_IDLE_LINE`] を返す)
    Idle,
}

impl IdentifyGate {
    const IDLE: u8 = 0;
    const RUNNING: u8 = 1;
    const CANCELED: u8 = 2;

    /// 照合を始める (前の印は下ろす)
    pub fn begin(&self) {
        self.0.store(Self::RUNNING, core::sync::atomic::Ordering::SeqCst);
    }

    /// 照合が終わった (印も下ろす)
    pub fn end(&self) {
        self.0.store(Self::IDLE, core::sync::atomic::Ordering::SeqCst);
    }

    /// `VEIN CANCEL`: 照合中なら印を立てる
    pub fn cancel(&self) -> CancelOutcome {
        use core::sync::atomic::Ordering::SeqCst;
        match self.0.compare_exchange(Self::RUNNING, Self::CANCELED, SeqCst, SeqCst) {
            Ok(_) => CancelOutcome::Requested,
            Err(Self::CANCELED) => CancelOutcome::AlreadyRequested,
            Err(_) => CancelOutcome::Idle,
        }
    }

    /// 打ち切りを求められているか
    pub fn is_canceled(&self) -> bool {
        self.0.load(core::sync::atomic::Ordering::SeqCst) == Self::CANCELED
    }
}

/// 照合が走っていないときの `VEIN CANCEL` の応答
pub const CANCEL_IDLE_LINE: &str = "VEIN CANCELED IDLE";

/// `VEIN CANCEL` で打ち切れる命令か (照合 = VERIFY を送るもの)。vein スレッドはこれの前後で
/// [`IdentifyGate::begin`] / [`IdentifyGate::end`] を呼ぶ
pub fn is_cancelable(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Identify | Command::IdentifyKeep | Command::IdentifyKeepAll | Command::IdentifyKeepLate | Command::Verify(_)
    )
}

/// 待ち時間 (ミリ秒)。**実機で未確認の値** — 合わなければここだけ直す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// 接続 (と削除・READ_ENROLL) の応答を待つ時間。接続で来なければ [`VeinError::NoModule`]
    pub connect_ms: u32,
    /// ENROLL の応答 (途中経過を含む) 1 つを待つ時間。指を置くまでの
    /// 待ちはモジュール側 (5 秒) が持つので、それより長くとる
    pub finger_ms: u32,
    /// READ_DATA の最初のバイトを待つ時間
    pub data_ms: u32,
    /// パケット・塊の途中でバイトの間が空いてよい時間
    pub idle_ms: u32,
}

impl Timeouts {
    /// 既定値。57600bps (遅い方) で 512 バイト + 2 は約 90ms、24 バイトは約 4ms
    pub const DEFAULT: Self = Self {
        connect_ms: 500,
        finger_ms: 15_000,
        data_ms: 1_000,
        idle_ms: 100,
    };
}

/// 読み直しの回数 (§1.2.6 の `ReadData` と同じく 1 塊につき 3 回まで読み直す)
pub const READ_RETRIES: usize = 3;
/// 登録中に途中経過を受け付ける回数の上限 (応答が途切れず続く故障で
/// スレッドを抱え込まないため)
pub const MAX_PROMPTS: usize = 32;
/// パケットの識別子を探すあいだに読み捨ててよいバイト数
const MAX_GARBAGE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecvError {
    /// 1 バイトも来なかった
    Silent,
    /// 途中で途絶えた・識別子が見つからない・和が合わない
    Broken,
}

/// `buf` を埋めるまで読む。最初のバイトは `first_ms`、以降は `idle_ms` 待つ
fn recv_exact(
    port: &mut dyn Port,
    buf: &mut [u8],
    first_ms: u32,
    idle_ms: u32,
) -> Result<(), RecvError> {
    let mut got = 0;
    while got < buf.len() {
        let wait = if got == 0 { first_ms } else { idle_ms };
        let n = port.recv(&mut buf[got..], wait);
        if n == 0 {
            return Err(if got == 0 {
                RecvError::Silent
            } else {
                RecvError::Broken
            });
        }
        got += n;
    }
    Ok(())
}

/// 応答パケットを 1 つ読む。識別子 `BB AA` までの前置きのゴミは読み捨てる
fn recv_packet(port: &mut dyn Port, first_ms: u32, idle_ms: u32) -> Result<Packet, RecvError> {
    let mut raw = [0u8; PACKET_LEN];
    let mut byte = [0u8; 1];
    recv_exact(port, &mut byte, first_ms, idle_ms)?;
    let mut prev = byte[0];
    let mut skipped = 0;
    loop {
        recv_exact(port, &mut byte, idle_ms, idle_ms).map_err(|_| RecvError::Broken)?;
        if [prev, byte[0]] == PREFIX {
            break;
        }
        skipped += 1;
        if skipped > MAX_GARBAGE {
            return Err(RecvError::Broken);
        }
        prev = byte[0];
    }
    raw[..2].copy_from_slice(&PREFIX);
    recv_exact(port, &mut raw[2..], idle_ms, idle_ms).map_err(|_| RecvError::Broken)?;
    parse_packet(&raw).map_err(|_| RecvError::Broken)
}

/// 応答が 1 つだけのコマンドを送り、その応答を読む (削除・READ_ENROLL)
fn exchange(port: &mut dyn Port, t: &Timeouts, cmd: u8, data: &[u8]) -> Result<Packet, VeinError> {
    port.discard_input();
    if !port.send(&command(cmd, data)) {
        return Err(VeinError::ReadFail);
    }
    let p = recv_packet(port, t.connect_ms, t.idle_ms).map_err(|e| match e {
        RecvError::Silent => VeinError::Timeout,
        RecvError::Broken => VeinError::ReadFail,
    })?;
    if p.cmd != cmd {
        return Err(VeinError::ReadFail);
    }
    Ok(p)
}

/// 接続する (§2.2.1)。応答が無ければモジュールが居ない ([`VeinError::NoModule`])。
/// 接続以外のコマンドは接続後でないと使えない
pub fn connect(port: &mut dyn Port, t: &Timeouts) -> Result<(), VeinError> {
    port.discard_input();
    if !port.send(&command(CMD_CONNECTION, DEFAULT_PASSWORD)) {
        return Err(VeinError::NoModule);
    }
    let p = recv_packet(port, t.connect_ms, t.idle_ms).map_err(|e| match e {
        RecvError::Silent => VeinError::NoModule,
        RecvError::Broken => VeinError::ReadFail,
    })?;
    if p.cmd != CMD_CONNECTION {
        return Err(VeinError::ReadFail);
    }
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    Ok(())
}

/// ID `id` を空けてから 1 回だけ登録する (§2.2.15 → §2.2.20。接続済みであること)。
/// 読み取り ([`capture`])・登録 ([`enroll`])・試験 ([`test_enroll`]) が共有する。送るバイトは ID だけが違う。
/// 途中経過 (置いて / 離して / 撮り直し) は `on_prompt` へ渡す。撮り直しは待たない ([`send_and_await_final`])
fn enroll_id(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    templates: u8,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<(), VeinError> {
    // 前回が途中で終わった残りを消す。未登録なら失敗が返るが、応答さえあればよい
    let id = id.to_le_bytes();
    exchange(port, t, CMD_CLEAR_ENROLL, &id)?;

    let mut req = [0u8; 12];
    req[..4].copy_from_slice(&id);
    req[5] = templates;
    req[10] = ENROLL_RETRIES;
    // テンプレートを複数撮るとき、1 枚撮れる (「離して」) たびにモジュールは次の指を待ち直す
    // (`XG_INPUT_FINGER`)。その「置いて」を [`Prompt::Replace`] (n 回目に置く) に替えて、端末が
    // 「もう一度置いてください」を鳴らせるようにする。撮れた直後に決め打ちの間で鳴らすと早すぎる
    // ので、モジュールが次を待ち始めた合図に合わせる (仕様書 §2.2.20 の例は 0.2 秒後に鳴らしている)。
    // 撮り直しの前の「離して」は send_and_await_final が渡さないので、ここに届く「離して」は撮れた回だけ
    let mut taken = 0u8;
    let mut released = false;
    let mut relay = |pr: Prompt| match pr {
        Prompt::Release => {
            taken += 1;
            released = true;
            on_prompt(pr);
        }
        Prompt::Place if released => {
            released = false;
            on_prompt(Prompt::Replace(taken + 1));
        }
        _ => on_prompt(pr),
    };
    let p = send_and_await_final(port, t, CMD_ENROLL, &req, &mut relay)?;
    // 途中経過は send_and_await_final が読み切っているので、ここに届くのは成功か失敗だけ。
    // 失敗のコードは `01 xx` なら xx、知らない `bData[0]` ならその値 ([`enroll_reply`] と同じ)
    if p.data[0] == XG_ERR_SUCCESS {
        return Ok(());
    }
    Err(VeinError::Rc(if p.data[0] == XG_ERR_FAIL {
        p.data[1]
    } else {
        p.data[0]
    }))
}

/// `cmd` を送り、途中経過 (置いて / 離して / 撮り直し) を `on_prompt` へ渡しながら
/// 最終の応答を待つ。ENROLL・VERIFY・READ_IMAGE が共有する。
///
/// 返すのは途中経過でない最初の応答 (成功も失敗コードもそのまま。意味づけは呼び出し側)。
/// 指が置かれず時間切れ (`01 0B`) は [`VeinError::NoFinger`]、途中経過が [`MAX_PROMPTS`] を超えて続いたら
/// [`VeinError::ReadFail`]。
///
/// **撮り直しは待たない** (2026-12-13、Refs #390): 最初の撮り直し (`01 11` / `01 09`) でその命令は失敗。
/// `Retry` を 1 回だけ渡し (端末が「配置を確認してください」等を 1 回鳴らす)、モジュールの残りの応答を
/// 黙って読み切って ([`drain_quietly`]) から [`VeinError::Rc`] (そのコード) を返す。
/// モジュールは撮り直しのたびに「離して」(`0x21`) を先に送る (本番: `0x21` の 1 ms 後に `0x11`) ので、
/// 「離して」の直後を [`RELEASE_PEEK_MS`] だけ見て、撮り直しが続くならその「離して」は渡さない
/// (撮れていないのに「離して」が鳴らないように)
fn send_and_await_final(
    port: &mut dyn Port,
    t: &Timeouts,
    cmd: u8,
    req: &[u8],
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Packet, VeinError> {
    port.discard_input();
    if !port.send(&command(cmd, req)) {
        return Err(VeinError::ReadFail);
    }
    // 「離して」の直後を覗いて読んだ応答 (次の周回で扱う)
    let mut held: Option<Packet> = None;
    for _ in 0..=MAX_PROMPTS {
        let p = match held.take() {
            Some(p) => p,
            None => recv_packet(port, t.finger_ms, t.idle_ms).map_err(|e| match e {
                RecvError::Silent => VeinError::Timeout,
                RecvError::Broken => VeinError::ReadFail,
            })?,
        };
        if p.cmd != cmd {
            return Err(VeinError::ReadFail);
        }
        match enroll_reply(&p) {
            EnrollReply::Prompt(Prompt::Retry(code)) => {
                // 撮り直さない: 案内を 1 回だけ渡し、モジュールが撮り直しをやめるまで黙って待つ
                on_prompt(Prompt::Retry(code));
                drain_quietly(port, t, cmd);
                return Err(VeinError::Rc(code));
            }
            EnrollReply::Prompt(Prompt::Release) => {
                match recv_packet(port, RELEASE_PEEK_MS, t.idle_ms) {
                    Ok(next) => {
                        let retry_follows = next.cmd == cmd
                            && matches!(enroll_reply(&next), EnrollReply::Prompt(Prompt::Retry(_)));
                        if !retry_follows {
                            on_prompt(Prompt::Release);
                        }
                        held = Some(next);
                    }
                    Err(RecvError::Silent) => on_prompt(Prompt::Release),
                    Err(RecvError::Broken) => return Err(VeinError::ReadFail),
                }
            }
            EnrollReply::Prompt(x) => on_prompt(x),
            EnrollReply::Failed(XG_ERR_TIME_OUT) => return Err(VeinError::NoFinger),
            EnrollReply::Done | EnrollReply::Failed(_) | EnrollReply::Unknown(_) => return Ok(p),
        }
    }
    // 途中経過が上限まで続いた = 応答の破損
    Err(VeinError::ReadFail)
}

/// 「離して」の直後に撮り直しが続くかを見る待ち (ミリ秒)。本番では `0x21` の 1 ms 後に `0x11` が
/// 届いた (2026-12-13)。撮れた回で次の応答がすぐ来ないときは「離して」がこの分だけ遅れて鳴る
pub const RELEASE_PEEK_MS: u32 = 200;

/// 撮り直しで命令を打ち切った後、モジュールが撮り直しをやめるまで (最終の応答 = 成功・失敗・指の待ちの時間切れ
/// `01 0B`) 応答を黙って読み捨てる。モジュールを止める命令は無く、残りの応答を次の命令に当てない
/// (当たると `READ_FAIL` / `TIMEOUT` になる)。1 つの応答を待つ上限は指を待つ上限 (`t.finger_ms`) と同じ —
/// モジュールは撮り直しのたびに指を待ち直し、指が離れれば待ちの時間切れ (実機で約 5 秒) で終わるので、
/// それより長く黙っていたら終わったとみなす。応答の数は [`MAX_PROMPTS`] まで
fn drain_quietly(port: &mut dyn Port, t: &Timeouts, cmd: u8) {
    for _ in 0..=MAX_PROMPTS {
        match recv_packet(port, t.finger_ms, t.idle_ms) {
            Ok(p) if p.cmd == cmd && matches!(enroll_reply(&p), EnrollReply::Prompt(_)) => {}
            _ => return,
        }
    }
}

/// 接続して作業用 ID に 1 回登録し、その登録データを読み出す
/// (§2.2.1 → §2.2.15 → §2.2.20 → §2.2.26 → §1.2.6 → §2.2.15)。
///
/// 戻り値はモジュールが返した大きさそのままの登録データ (ここでは解釈しない。ホストへ
/// 送る特徴量は [`extract_chara`] で取り出す)。
/// 登録中の途中経過は `on_prompt` へ渡す (端末が「離して」の合図を鳴らす)。
/// 案内音声 (置いて / もう一度) はホストが `VEIN SAY` で鳴らす
pub fn capture(
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Vec<u8>, VeinError> {
    // 1. 接続。応答が無ければモジュールが居ない
    connect(port, t)?;

    // 2.-3. 作業用 ID を空けて、1 回だけ登録する (途中経過は on_prompt へ)
    enroll_id(port, t, SCRATCH_ID, ENROLL_TEMPLATES, on_prompt)?;
    // 4.-5. 登録データを読む
    let out = read_enroll(port, t, SCRATCH_ID)?;

    // 6. 作業用 ID を消して終わる。失敗しても読めた分は返す (次の読み取りの 2. で消える)
    let _ = exchange(port, t, CMD_CLEAR_ENROLL, &SCRATCH_ID.to_le_bytes());
    Ok(out)
}

/// 撮って照合 ([`capture_identify`]) で読む記録の先頭の長さ: テンプレートの見出し 0x20 + AES の見出し (0xc か 8) +
/// 記録の見出し 0x40 と 1 本目 ([`vein_match_search::ENTRY`]) を覆う暗号のブロック。1 本だけ撮った記録の 2〜6 本目の
/// 枠は空なので、ここから先は読まない (8 KB を読むと 115200bps で 1.5 秒、この長さなら 3 塊)
pub const FRESH_PREFIX_LEN: usize = 0x20 + 0xc + ((0x40 + vein_match_search::ENTRY + 15) & !15);

/// ID `id` の登録データの**先頭だけ**を読み、1 本だけの記録に組み直す ([`complete_fresh_record`])。
/// 組み直せない形 (AES のみの mode 1 でない等) なら全部を読み直す (先頭から READ_DATA。接続済みであること)
fn read_fresh_record(port: &mut dyn Port, t: &Timeouts, id: u32) -> Result<Vec<u8>, VeinError> {
    let p = exchange(port, t, CMD_READ_ENROLL, &id.to_le_bytes())?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    let size = usize::from(p.data[1]) + usize::from(p.data[2]) * 256;
    if !(1..=CHARA_MAX).contains(&size) {
        return Err(VeinError::ReadFail);
    }
    if size > FRESH_PREFIX_LEN {
        let prefix = read_data(port, t, CMD_READ_ENROLL, FRESH_PREFIX_LEN)?;
        if let Some(record) = complete_fresh_record(&prefix) {
            return Ok(record);
        }
    }
    read_data(port, t, CMD_READ_ENROLL, size)
}

/// 登録データ (テンプレート) の先頭 `prefix` から記録の見出しと 1 本目を取り出し、1 本だけの記録
/// (mode 1、`vein_match_search::build_template`) に組み直す。AES は ECB (ブロックごとに独立) なので先頭だけ解ける。
/// 件の中身には触らない (サーバーの `mix_templates` が件を写して並べ直すのと同じ)。学習記録は捨てる。
/// 形が違えば `None`
pub fn complete_fresh_record(prefix: &[u8]) -> Option<Vec<u8>> {
    const HEAD: usize = 0x40;
    if prefix.len() < 0x20 || !prefix.starts_with(&TEMPLATE_MAGIC) || prefix[6] != 1 {
        return None;
    }
    let mut body = prefix[0x20..].to_vec();
    let hdr_len = match body.get(..2) {
        Some([0xea, 0xae]) => 0xc,
        Some([0xee, 0xaa]) => 8,
        _ => return None,
    };
    let blocks = body.len().checked_sub(hdr_len)? & !15;
    body.truncate(hdr_len + blocks);
    // 和は読んだ分だけで取り直す (元の和は 8 KB 全部の和)
    let sum = body[hdr_len..].iter().fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
    body[2..4].copy_from_slice(&sum.to_le_bytes());
    let plain = vein_match_search::aes_unwrap(&body).ok()?;
    let used = HEAD + vein_match_search::ENTRY;
    if plain.len() < used
        || u16::from_le_bytes([plain[0], plain[1]]) != vein_match_search::RECORD_MAGIC
        || plain[3] != 2
        || plain[0xd] == 0
    {
        return None;
    }
    let mut r = vec![0u8; vein_match_search::REC_SIZE];
    r[..used].copy_from_slice(&plain[..used]);
    r[0xd] = 1;
    // 見出しの和はグループ (+0xc) を入れる前の値 (vein-match の make_record / mix_templates と同じ)
    let group = r[0xc];
    r[0xc] = 0;
    r[2] = r[4..HEAD].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    r[0xc] = group;
    let user = u32::from_le_bytes([r[8], r[9], r[10], r[11]]);
    vein_match_search::build_template(&r, user, 1, &[]).ok()
}

/// ID `id` の登録データを読む (接続済みであること。READ_ENROLL → READ_DATA)。
/// 読み取り ([`capture`]) と登録 ([`enroll`]) が共有する
fn read_enroll(port: &mut dyn Port, t: &Timeouts, id: u32) -> Result<Vec<u8>, VeinError> {
    // 登録データの大きさ
    let p = exchange(port, t, CMD_READ_ENROLL, &id.to_le_bytes())?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    let size = usize::from(p.data[1]) + usize::from(p.data[2]) * 256;
    if !(1..=CHARA_MAX).contains(&size) {
        return Err(VeinError::ReadFail);
    }

    read_data(port, t, CMD_READ_ENROLL, size)
}

/// ID `id` の登録データを**覚え込み (学習記録) ごと**読む (接続済みであること)。READ_ENROLL を
/// len 6 (`id` u32 LE + [`READ_ENROLL_STUDY`] + `0`) で送ると、応答の大きさが `bData[1..5]` の **u32 LE**
/// で返り (素の READ_ENROLL は 2 バイト)、続く READ_DATA 種別 0x22 で登録 + 覚えが読める
fn read_enroll_study(port: &mut dyn Port, t: &Timeouts, id: u32) -> Result<Vec<u8>, VeinError> {
    let mut arg = [0u8; 6];
    arg[..4].copy_from_slice(&id.to_le_bytes());
    arg[4] = READ_ENROLL_STUDY;
    let p = exchange(port, t, CMD_READ_ENROLL, &arg)?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    let size = u32::from_le_bytes([p.data[1], p.data[2], p.data[3], p.data[4]]) as usize;
    if !(1..=STUDY_READ_MAX).contains(&size) {
        return Err(VeinError::ReadFail);
    }
    read_data(port, t, CMD_READ_ENROLL, size)
}

/// 分割読み出し (READ_DATA、種別 `kind`) で `size` バイトを読む。塊ごとに和を確かめ、合わなければ読み直す。
/// 登録データ ([`read_enroll`]) と生画像 ([`test_image`]) が共有する
fn read_data(port: &mut dyn Port, t: &Timeouts, kind: u8, size: usize) -> Result<Vec<u8>, VeinError> {
    let mut out = Vec::with_capacity(size);
    let mut buf = vec![0u8; UART_DATA_PACKET_MAX + 2];
    for (offset, len) in chunks(size) {
        let mut ok = false;
        for _ in 0..READ_RETRIES {
            port.discard_input();
            let req = read_data_request(CMD_READ_DATA, kind, offset as u32, len as u32);
            if !port.send(&req) {
                continue;
            }
            if recv_exact(port, &mut buf[..len + 2], t.data_ms, t.idle_ms).is_err() {
                continue;
            }
            if let Some(data) = verify_chunk(&buf[..len + 2], len) {
                out.extend_from_slice(data);
                ok = true;
                break;
            }
        }
        if !ok {
            return Err(VeinError::ReadFail);
        }
    }
    Ok(out)
}

/// 試験用コマンド (`VEIN TEST …`)。モジュール自身の登録と照合で撮像を確かめる診断で、
/// 運用の画面からは送らない (指静脈の確認タブだけ)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestCommand {
    /// `VEIN TEST ENROLL <id>`: ID に登録してモジュールに残す
    Enroll(u32),
    /// `VEIN TEST VERIFY <id>`: ID で 1:1 照合する。`0` は 1:N (登録済み全員から探す、§2.2.21)
    Verify(u32),
    /// `VEIN TEST CLEAR <id>`: ID の登録を消す
    Clear(u32),
    /// `VEIN TEST CAPACITY`: 登録ユーザー数と登録できる上限を返す
    Capacity,
    /// `VEIN TEST SYSINFO`: モジュールの設定 (GET_SYSTEM_INFO の応答のデータ部) をそのまま返す
    SysInfo,
    /// `VEIN TEST IMAGE`: 撮影して生画像を返す (READ_IMAGE、[`CMD_READ_IMAGE`])
    Image,
    /// `VEIN TEST DEBUG`: モジュールの動作記録 (GET_DEBUG → READ_DATA 0x26) を行ごとに返す ([`test_debug`])。
    /// 点数の取り方 ([`parse_match_log`]) を実機の行で確かめるため
    Debug,
    /// `VEIN TEST READ <id>`: ID の登録データ (READ_ENROLL → READ_DATA) をそのまま読み、`VEIN RECORD` 行で返す
    /// ([`test_read`])。照合を重ねるとモジュールが記録 (学習記録を含む) を書き換えるかを、前後で比べて確かめるため
    Read(u32),
    /// `VEIN TEST RAW <待ち ms> <16 進>`: バイト列をそのまま UART へ送り、返ってきたバイトをそのまま返す
    /// ([`test_raw`])。仕様書にない命令 (指紋互換の EF01 形式、GET_DEBUG 0x26 など) が通じるかを
    /// ホスト側で組み立てて確かめるため (ippoan/alc-app#436)
    Raw { wait_ms: u32, bytes: Vec<u8> },
    /// `VEIN TEST RAWQ <16 進>`: バイト列を送らずに端末の中にためる ([`RawQueue`])。次の `VEIN TEST RAW` が
    /// ためた分の後ろに自分の分をつないで 1 回で流す。指紋互換の DownChar は命令の直後にデータが
    /// 続かないとモジュールが受信を打ち切る (`SynoRevDataEndPkt TIMEOUT`) が、コンソールの 1 行
    /// ([`RAW_SEND_MAX`]) には 1 人分 (700〜850 バイト) が載らないため (ippoan/alc-app#436)
    RawQueue(Vec<u8>),
    /// `VEIN TEST RAWGAP <ms>`: 次からの `VEIN TEST RAW` で、ためた 1 行ずつ (= 1 枠ずつ) の間に置く
    /// 間隔 (0〜[`RAW_GAP_MAX_MS`])。指紋互換の DownChar は、データの枠を詰めて流すと 1 枠ずつ取りこぼし、
    /// 間が空きすぎると打ち切るので、通る間隔を探すため (ippoan/alc-app#436)
    RawGap(u32),
    /// `VEIN TEST BAUD <0〜4>`: モジュールの UART の速度を [`BAUD_RATES`] の番号で書き ([`test_baud`])、
    /// 端末の側も同じ速度に切り替えて接続し直す。記録の読み出し (8 KB) を速くできるかを確かめるため
    Baud(u8),
}

/// `VEIN TEST RAW` で一度に送れるバイト数の上限 (SYNC WRITE の 1 行と同じ)
pub const RAW_SEND_MAX: usize = WRITE_LINE_MAX;
/// `VEIN TEST RAW` の最初の 1 バイトを待つ上限 (ミリ秒)。指を待つ命令 (撮影) も試せる長さ
pub const RAW_WAIT_MAX_MS: u32 = 30_000;
/// `VEIN TEST RAWQ` でためられるバイト数の上限
pub const RAW_QUEUE_MAX: usize = 4096;

/// `VEIN TEST RAWGAP` の上限 (ミリ秒)
pub const RAW_GAP_MAX_MS: u32 = 1_000;

/// `VEIN TEST RAWQ` でためたバイト列。1 行 = 1 枠のまま持つ (`VEIN TEST RAWGAP` の間隔は枠の間に置く)。
/// `VEIN TEST RAW` が [`RawQueue::take_with`] で空にする
#[derive(Debug, Default)]
pub struct RawQueue(Vec<Vec<u8>>);

impl RawQueue {
    /// 1 枠として後ろにつなぐ。合わせて [`RAW_QUEUE_MAX`] を超えるなら全部捨てて `Err` (半端なまま流さない)。
    /// 戻り値はためたバイト数
    pub fn push(&mut self, bytes: &[u8]) -> Result<usize, String> {
        if self.len() + bytes.len() > RAW_QUEUE_MAX {
            self.0.clear();
            return Err(format!("ERR VEIN: RAWQ は合わせて {RAW_QUEUE_MAX} バイトまでです (ためた分は捨てた)"));
        }
        self.0.push(bytes.to_vec());
        Ok(self.len())
    }

    fn len(&self) -> usize {
        self.0.iter().map(Vec::len).sum()
    }

    /// ためた枠の後ろに `tail` を最後の枠としてつないで返し、空にする
    pub fn take_with(&mut self, tail: &[u8]) -> Vec<Vec<u8>> {
        let mut all = core::mem::take(&mut self.0);
        all.push(tail.to_vec());
        all
    }
}

/// `VEIN TEST RAWGAP <ms>`
pub fn raw_gap_line(ms: u32) -> String {
    format!("VEIN TEST RAWGAP {ms}")
}

/// `VEIN TEST RAWQ <ためたバイト数>`
pub fn raw_queue_line(len: usize) -> String {
    format!("VEIN TEST RAWQ {len}")
}

/// 本番の口 (ippoan/alc-app#436 の M-b: 照合を端末のモジュールで行う)。結果は [`run`] が返す行
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `VEIN ENROLL <id> [<本数>]`: テンプレートを本数 (省略は [`ENROLL_TEMPLATES_PRODUCTION`]、
    /// 1〜[`ENROLL_TEMPLATES_MAX`]) だけ撮って登録 → 記録全体を返す
    Enroll(u32, u8),
    /// `VEIN IDENTIFY`: 1:N 照合 (VERIFY 0)
    Identify,
    /// `VEIN IDENTIFY KEEP`: 置いた 1 回の指を作業用 ID に 1 本撮ってから、離さずに 1:N 照合する
    /// ([`capture_identify`])。当たれば撮った記録も返す (照合でモジュールが撮った指は外へ出ないため)
    IdentifyKeep,
    /// `VEIN IDENTIFY KEEP ALL`: [`Command::IdentifyKeep`] と同じだが、外れても撮った記録を返す
    /// (モジュールの判定とホストの照合を同じ 1 回の撮影で比べる。alc-app の影の照合が使う)
    IdentifyKeepAll,
    /// `VEIN IDENTIFY KEEP LATE`: 照合を先に済ませて結果の行を出し、当たった回だけその後で作業用 ID に 1 本撮って
    /// 記録を返す ([`identify_keep_late`])。利用者が待つ区間を素の IDENTIFY と同じにする
    IdentifyKeepLate,
    /// `VEIN VERIFY <id>`: 1:1 照合 (VERIFY <id>)。免許証で本人が決まった後に使う
    Verify(u32),
    /// `VEIN SYNC WRITE …`: サーバーの記録をモジュールの ID へ書く
    SyncWrite(WriteCommand),
    /// `VEIN SYNC CLEAR <id>`: ID の登録を消す
    SyncClear(u32),
    /// `VEIN SYNC INFO`: モジュールの登録人数と上限 (モジュールを入れ替えたかの見分けに使う)
    SyncInfo,
    /// `VEIN SYNC READ <id> STUDY`: ID の記録を覚え込み (照合で当たるたびにモジュールが足す撮影) ごと読み、
    /// `VEIN RECORD` 行で返す ([`read_enroll_study`])。書き換えはしない
    SyncReadStudy(u32),
    /// `VEIN SECURITY [<0-2>]`: 照合の厳しさ (安全レベル) を読む (`None`) / 書いて読み直す (`Some`)
    Security(Option<u8>),
    /// `VEIN AUTO ON <秒>` (`Some`) / `VEIN AUTO OFF` (`None`): 待機中の見張りが指を見つけたら、ファームが自分で
    /// 素の IDENTIFY を走らせる ([`AutoIdentify`])。UART には触れない (vein スレッドが状態だけ持つ)
    Auto(Option<u16>),
}

/// `VEIN SYNC WRITE …`。外から受けた登録データを ID へ書く。
/// **データ (生体情報) を持つので、`Debug` は大きさだけを出す** (ログに hex を残さない)
#[derive(Clone, PartialEq, Eq)]
pub enum WriteCommand {
    /// `VEIN SYNC WRITE <id> [STUDY] <offset> <hex>`: 組み立て中のデータへ続ける (offset 0 は最初から)。
    /// `study` は覚え込みごとの記録 (上限・下限が [`TemplateAssembler::new`] で変わる)
    Chunk { id: u32, offset: usize, data: Vec<u8>, study: bool },
    /// `VEIN SYNC WRITE <id> [STUDY] END`: 組み上がったものを ID へ書く。`study` は組み立てたときと同じこと
    End { id: u32, study: bool },
}

impl core::fmt::Debug for WriteCommand {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Chunk { id, offset, data, study } => {
                let study = if *study { ", STUDY" } else { "" };
                write!(f, "Chunk(id={id}, offset={offset}, len={}{study})", data.len())
            }
            Self::End { id, study } => write!(f, "End(id={id}{})", if *study { ", STUDY" } else { "" }),
        }
    }
}

/// 外から受けた登録データの組み立て中のもの (ID ごとに 1 つ)。offset の連続と上限を見る。
/// 上限・下限は素の記録で `1..=`[`CHARA_MAX`]、覚え込みごと (STUDY) で
/// [`STUDY_WRITE_MIN`]`..=`[`STUDY_READ_MAX`] (下限は END で見る)
#[derive(Debug, Default)]
pub struct TemplateAssembler {
    id: u32,
    buf: Vec<u8>,
    min: usize,
    max: usize,
}

impl TemplateAssembler {
    fn new(id: u32, study: bool) -> Self {
        let (min, max) = if study { (STUDY_WRITE_MIN, STUDY_READ_MAX) } else { (1, CHARA_MAX) };
        Self { id, buf: Vec::new(), min, max }
    }

    /// 覚え込みごとの記録か (END の `STUDY` の有無と突き合わせる)
    fn study(&self) -> bool {
        self.max == STUDY_READ_MAX
    }

    /// 続きを足す。`offset` は今までの長さと一致していること。戻り値は次の offset
    fn push(&mut self, offset: usize, bytes: &[u8]) -> Result<usize, VeinError> {
        if offset != self.buf.len() {
            return Err(VeinError::WriteSeq);
        }
        if self.buf.len() + bytes.len() > self.max {
            return Err(VeinError::WriteTooBig);
        }
        self.buf.extend_from_slice(bytes);
        Ok(self.buf.len())
    }
}

/// 数字だけの ID を読み、`min..=max` に入るものだけを返す
fn parse_id_in(s: &str, min: u32, max: u32) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok().filter(|id| (min..=max).contains(id))
}

/// 試験用の ID を読む。[`TEST_ID_MIN`]〜[`TEST_ID_MAX`] の数字だけ (1 は作業用なので不可)
pub fn parse_test_id(s: &str) -> Option<u32> {
    parse_id_in(s, TEST_ID_MIN, TEST_ID_MAX)
}

/// 本番の口の ID を読む。[`MODULE_ID_MIN`]〜[`MODULE_ID_MAX`] の数字だけ (1 は作業用、2〜9 は試験用なので不可)
pub fn parse_module_id(s: &str) -> Option<u32> {
    parse_id_in(s, MODULE_ID_MIN, MODULE_ID_MAX)
}

/// 試験: 接続して ID に登録する。モジュールに残す (READ_ENROLL も削除もしない)
pub fn test_enroll(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<(), VeinError> {
    connect(port, t)?;
    enroll_id(port, t, id, ENROLL_TEMPLATES, on_prompt)
}

/// 試験: 接続して ID で照合する。**ID `0` は 1:N (§2.2.21)**: 登録済み全員から探し、成功なら
/// 応答の `bData[1..5]` (LE) が当たった ID。戻り値は最終応答のデータ部 (`bData[0]` = RC)。
/// 非対応 (`01 10`) は [`VeinError::Unsupported`]
pub fn test_verify(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<[u8; DATA_LEN], VeinError> {
    connect(port, t)?;
    let p = send_and_await_final(port, t, CMD_VERIFY, &id.to_le_bytes(), on_prompt)?;
    if p.data[0] == XG_ERR_FAIL && p.data[1] == XG_ERR_NO_SUPPORT {
        return Err(VeinError::Unsupported);
    }
    Ok(p.data)
}

/// 接続して ID の登録を消す (試験の `VEIN TEST CLEAR` と同期の `VEIN SYNC CLEAR`)。
/// 未登録の ID は失敗コード (`ERR VEIN RC=…`) が返る
pub fn clear(port: &mut dyn Port, t: &Timeouts, id: u32) -> Result<(), VeinError> {
    connect(port, t)?;
    let p = exchange(port, t, CMD_CLEAR_ENROLL, &id.to_le_bytes())?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    Ok(())
}

/// 接続して安全レベル (照合の厳しさ) を読む (GET_SYSTEM_INFO の `bData[5]`)
pub fn read_security(port: &mut dyn Port, t: &Timeouts) -> Result<u8, VeinError> {
    connect(port, t)?;
    let p = exchange(port, t, CMD_GET_SYSTEM_INFO, &[])?;
    setting_ok(&p)?;
    Ok(p.data[SYSINFO_SECURITY_AT])
}

/// 設定の読み書きの応答: 成功なら `Ok`、非対応 (`01 10`) は [`VeinError::Unsupported`]、ほかは [`VeinError::Rc`]
fn setting_ok(p: &Packet) -> Result<(), VeinError> {
    match (p.data[0], p.data[1]) {
        (XG_ERR_SUCCESS, _) => Ok(()),
        (XG_ERR_FAIL, XG_ERR_NO_SUPPORT) => Err(VeinError::Unsupported),
        (_, code) => Err(VeinError::Rc(code)),
    }
}

/// 接続して安全レベルを `level` (0〜[`SECURITY_LEVEL_MAX`]) に書き、読み直した値を返す
pub fn write_security(port: &mut dyn Port, t: &Timeouts, level: u8) -> Result<u8, VeinError> {
    connect(port, t)?;
    setting_ok(&exchange(port, t, CMD_SET_SECURITY_LEVEL, &[level])?)?;
    read_security(port, t)
}

/// `VEIN SECURITY <レベル>`
pub fn security_line(level: u8) -> String {
    format!("VEIN SECURITY {level}")
}

/// `VEIN TEST ENROLLED <id>`
pub fn test_enrolled_line(id: u32) -> String {
    format!("VEIN TEST ENROLLED {id}")
}

/// `VEIN TEST CLEARED <id>`
pub fn test_cleared_line(id: u32) -> String {
    format!("VEIN TEST CLEARED {id}")
}

/// 試験: 接続して登録ユーザー数と上限を読む (GET_ENROLL_INFO、§2.2.18)。
/// 戻り値は (`bData[1..5]` LE = 登録ユーザー数, `bData[9..13]` LE = 上限)
pub fn test_capacity(port: &mut dyn Port, t: &Timeouts) -> Result<(u32, u32), VeinError> {
    connect(port, t)?;
    let p = exchange(port, t, CMD_GET_ENROLL_INFO, &[])?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    let word = |i: usize| u32::from_le_bytes([p.data[i], p.data[i + 1], p.data[i + 2], p.data[i + 3]]);
    Ok((word(1), word(9)))
}

/// `VEIN TEST CAPACITY USERS=<登録ユーザー数> MAX=<上限>`
pub fn test_capacity_line(users: u32, max: u32) -> String {
    format!("VEIN TEST CAPACITY USERS={users} MAX={max}")
}

/// 試験: 接続してモジュールの設定を読む (GET_SYSTEM_INFO、[`CMD_GET_SYSTEM_INFO`])。
/// 戻り値は応答のデータ部そのまま (`bData[0]` = RC)。失敗コードも解釈せずに返す (読み方を実機で決めるため)。
/// 非対応 (`01 10`) だけは [`VeinError::Unsupported`]
pub fn test_sysinfo(port: &mut dyn Port, t: &Timeouts) -> Result<[u8; DATA_LEN], VeinError> {
    connect(port, t)?;
    let p = exchange(port, t, CMD_GET_SYSTEM_INFO, &[])?;
    if p.data[0] == XG_ERR_FAIL && p.data[1] == XG_ERR_NO_SUPPORT {
        return Err(VeinError::Unsupported);
    }
    Ok(p.data)
}

/// 試験: 接続してモジュールの UART の速度を番号 `idx` (0〜4、[`BAUD_RATES`]) で書く ([`CMD_SET_BAUDRATE`])。
/// 応答は今の速度で返る。端末の側の速度を切り替えるのは呼び出し側
pub fn test_baud(port: &mut dyn Port, t: &Timeouts, idx: u8) -> Result<(), VeinError> {
    connect(port, t)?;
    setting_ok(&exchange(port, t, CMD_SET_BAUDRATE, &[idx])?)
}

/// `VEIN TEST BAUD` の成功の行 (端末の側も切り替えて接続し直せた)
pub fn test_baud_line(bps: u32) -> String {
    format!("VEIN TEST BAUD OK BAUD={bps}")
}

/// 速い方の速度の番号 ([`BAUD_RATES`] の 115200)。8 KB の記録の読み出しが 57600 の 2.3 秒から 1.5 秒になる
/// (`VEIN IDENTIFY KEEP` の通しで 4.9 → 3.8 秒、2026-11-04 実機)
pub const BAUD_FAST_INDEX: u8 = 4;
/// 速い方の速度 (bps)。端末の UART はこの速度で開く
pub const BAUD_FAST: u32 = BAUD_RATES[BAUD_FAST_INDEX as usize];
/// 速度を書いてから端末の側を切り替えるまでの間 (応答を出し切ったモジュールが切り替わるのを待つ)
pub const BAUD_SETTLE_MS: u32 = 50;

/// 今の速度 `bps` で接続を試し、答えなければほかの速度 (速い方から) を試す。話せた速度を返す。
/// どれでも答えなければ `bps` に戻して `None`。
/// モジュールは速度の設定を電源を切っても覚えている (2026-11-04 実機) ので、どの速度にいるかは分からない
pub fn find_baud(port: &mut dyn Port, t: &Timeouts, bps: u32) -> Option<u32> {
    if connect(port, t).is_ok() {
        return Some(bps);
    }
    for &other in BAUD_RATES.iter().rev().filter(|b| **b != bps) {
        port.set_baud(other);
        if connect(port, t).is_ok() {
            return Some(other);
        }
    }
    port.set_baud(bps);
    None
}

/// 今 `bps` で話しているモジュールの速度を番号 `idx` に書き、端末の側も切り替えて接続し直す。新しい速度を返す。
/// 新しい速度で答えなければ端末の側を `bps` に戻して、その失敗を返す (呼び出し側が [`find_baud`] で探し直す)
pub fn switch_baud(port: &mut dyn Port, t: &Timeouts, idx: u8, bps: u32) -> Result<u32, VeinError> {
    let new = BAUD_RATES[usize::from(idx)];
    test_baud(port, t, idx)?;
    port.pause(BAUD_SETTLE_MS);
    port.set_baud(new);
    if let Err(e) = connect(port, t) {
        port.set_baud(bps);
        return Err(e);
    }
    Ok(new)
}

/// 起動時の速度合わせ ([`bring_up_baud`]) の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaudUp {
    /// もう速い方 ([`BAUD_FAST`]) だった
    Fast,
    /// この速度 (bps) から速い方へ切り替えた
    Switched(u32),
    /// 切り替えられず、この速度 (bps) のまま
    Kept(u32, VeinError),
    /// どの速度でも答えない (モジュールが無い・電源が無い)
    NoModule,
}

/// 起動時に 1 回: モジュールの速度を探し、速い方でなければ速い方へ切り替える。端末の側の今の速度と結果を返す。
/// 端末の UART は [`BAUD_FAST`] で開いておく (切り替え済みの機体は 1 回目の接続で済む)
pub fn bring_up_baud(port: &mut dyn Port, t: &Timeouts) -> (u32, BaudUp) {
    let Some(now) = find_baud(port, t, BAUD_FAST) else {
        return (BAUD_FAST, BaudUp::NoModule);
    };
    if now == BAUD_FAST {
        return (now, BaudUp::Fast);
    }
    match switch_baud(port, t, BAUD_FAST_INDEX, now) {
        Ok(new) => (new, BaudUp::Switched(now)),
        Err(e) => (find_baud(port, t, now).unwrap_or(now), BaudUp::Kept(now, e)),
    }
}

/// 試験: 接続して撮影し、生画像を読む ([`CMD_READ_IMAGE`] → READ_DATA 種別 `0x24`)。
/// 戻り値は (幅, 高さ, 画素 (幅 × 高さ バイト))。撮影の途中経過 (置いて / 離して / 撮り直し) は
/// 登録と同じく `on_prompt` へ渡す。非対応 (`01 10`) は [`VeinError::Unsupported`]、他の失敗コードは
/// [`VeinError::Rc`]、幅 × 高さが 0 か [`IMAGE_MAX`] を超えるなら [`VeinError::ReadFail`]
pub fn test_image(
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<(u16, u16, Vec<u8>), VeinError> {
    connect(port, t)?;
    let p = send_and_await_final(port, t, CMD_READ_IMAGE, &[0u8; 6], on_prompt)?;
    match (p.data[0], p.data[1]) {
        (XG_ERR_SUCCESS, _) => {}
        (XG_ERR_FAIL, XG_ERR_NO_SUPPORT) => return Err(VeinError::Unsupported),
        (XG_ERR_FAIL, code) => return Err(VeinError::Rc(code)),
        (other, _) => return Err(VeinError::Rc(other)),
    }
    let w = u16::from_le_bytes([p.data[1], p.data[2]]);
    let h = u16::from_le_bytes([p.data[3], p.data[4]]);
    let size = usize::from(w) * usize::from(h);
    if !(1..=IMAGE_MAX).contains(&size) {
        return Err(VeinError::ReadFail);
    }
    Ok((w, h, read_data(port, t, CMD_READ_IMAGE, size)?))
}

/// `VEIN TEST DEBUG` の 1 行の長さの上限 (文字)。これを超える行は切る
pub const DEBUG_LINE_MAX: usize = 200;

/// 試験: 接続して動作記録を読み、`VEIN TEST DEBUG <行>` の列と
/// `VEIN TEST DEBUG END <行数>` にする (NUL は落とし、空行は飛ばし、長い行は [`DEBUG_LINE_MAX`] 文字で切る)。
/// 送るのは接続と GET_DEBUG 0x26 / READ_DATA 0x26 だけ ([`read_match_log`] と同じ)
pub fn test_debug(port: &mut dyn Port, t: &Timeouts) -> Result<Vec<String>, VeinError> {
    connect(port, t)?;
    let raw = read_debug_log(port, t)?;
    Ok(debug_lines(&String::from_utf8_lossy(&raw)))
}

/// 試験: 接続して ID `id` の登録データを読み、[`record_lines`] の行 (`VEIN RECORD <id> …` / `… END <総バイト数>`) にする。
/// 送るのは接続と READ_ENROLL / READ_DATA だけ (仕様書の命令。登録の [`enroll`] の読み出しと同じ)。書き換えはしない
pub fn test_read(port: &mut dyn Port, t: &Timeouts, id: u32) -> Result<Vec<String>, VeinError> {
    connect(port, t)?;
    Ok(record_lines(id, &read_enroll(port, t, id)?))
}

/// `VEIN SYNC READ <id> STUDY`: 接続して ID `id` の記録を覚え込みごと読み ([`read_enroll_study`])、
/// [`record_lines`] の行にする。書き換えはしない
pub fn sync_read_study(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
) -> Result<Vec<String>, VeinError> {
    connect(port, t)?;
    Ok(record_lines(id, &read_enroll_study(port, t, id)?))
}

/// [`test_debug`] の行づくり
pub fn debug_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .split(['\n', '\r', '\0'])
        .filter(|l| !l.trim().is_empty())
        .map(|l| format!("VEIN TEST DEBUG {}", l.chars().take(DEBUG_LINE_MAX).collect::<String>()))
        .collect();
    lines.push(format!("VEIN TEST DEBUG END {}", lines.len()));
    lines
}

/// `VEIN TEST IMAGE` の成功の行: 画素を [`RECORD_LINE_MAX`] バイトずつ
/// `VEIN TEST IMAGE <offset> <大文字 16 進>` にし、最後に `VEIN TEST IMAGE END <幅> <高さ> <総バイト数>`。
/// 行は読み終えてから続けて出す (途中に `ERR` は挟まらない)
pub fn image_lines(w: u16, h: u16, img: &[u8]) -> Vec<String> {
    use core::fmt::Write;
    let mut lines: Vec<String> = img
        .chunks(RECORD_LINE_MAX)
        .enumerate()
        .map(|(i, part)| {
            let mut s = format!("VEIN TEST IMAGE {} ", i * RECORD_LINE_MAX);
            for b in part {
                let _ = write!(s, "{b:02X}");
            }
            s
        })
        .collect();
    lines.push(format!("VEIN TEST IMAGE END {w} {h} {}", img.len()));
    lines
}

/// 試験: `frames` を順に、枠も和も付けずにそのまま送り (枠の間に `gap_ms` を置く)、返ってきたバイトをそのまま返す。
/// 接続 (CONNECTION) もしない — 送る側が枠ごと組み立てる。最初の 1 バイトを `wait_ms` まで待ち、
/// その後はバイトの間が `t.idle_ms` 空くか [`RECORD_LINE_MAX`] バイトたまるまで読む (0 バイトなら空で返す)
pub fn test_raw(
    port: &mut dyn Port,
    t: &Timeouts,
    wait_ms: u32,
    frames: &[Vec<u8>],
    gap_ms: u32,
) -> Result<Vec<u8>, VeinError> {
    port.discard_input();
    for (i, f) in frames.iter().enumerate() {
        // 枠の間にだけ置く。UART の送信バッファに渡した時点から数える (57600bps で 1 バイト約 0.17ms の
        // 送出時間を含む)
        if i > 0 && gap_ms > 0 {
            port.pause(gap_ms);
        }
        if !port.send(f) {
            return Err(VeinError::ReadFail);
        }
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    let mut wait = wait_ms;
    while out.len() < RECORD_LINE_MAX {
        let room = buf.len().min(RECORD_LINE_MAX - out.len());
        let n = port.recv(&mut buf[..room], wait);
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        wait = t.idle_ms;
    }
    Ok(out)
}

/// `VEIN TEST RAW RX=<大文字 16 進>` (何も返らなければ `RX=` のまま)
pub fn test_raw_line(rx: &[u8]) -> String {
    use core::fmt::Write;
    let mut s = String::from("VEIN TEST RAW RX=");
    for b in rx {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// `VEIN TEST SYSINFO RC=<1 バイト目> DATA=<残り>` (大文字 16 進。生体データは含まない)
pub fn test_sysinfo_line(data: &[u8]) -> String {
    use core::fmt::Write;
    let rc = data.first().copied().unwrap_or(0);
    let mut s = format!("VEIN TEST SYSINFO RC={rc:02X} DATA=");
    for b in data.get(1..).unwrap_or(&[]) {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// ID `id` の登録データを書く (接続済みであること。WRITE_ENROLL → WRITE_DATA、§2.2.27 / §2.2.25)。
/// `data` は 1 バイト以上 (大きさは問わない。覚え込みごとの記録 ([`STUDY_READ_MAX`] まで) もそのまま書ける)。塊ごとに和を付けて送り、応答が成功でなければ
/// 3 回まで送り直す。**フラッシュに書く**
fn write_enroll(port: &mut dyn Port, t: &Timeouts, id: u32, data: &[u8]) -> Result<(), VeinError> {
    let mut d = [0u8; 8];
    d[..4].copy_from_slice(&id.to_le_bytes());
    d[4..].copy_from_slice(&(data.len() as u32).to_le_bytes());
    let p = exchange(port, t, CMD_WRITE_ENROLL, &d)?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    for (offset, len) in chunks(data.len()) {
        let body = &data[offset..offset + len];
        let mut req = read_data_request(CMD_WRITE_DATA, CMD_WRITE_ENROLL, offset as u32, len as u32).to_vec();
        req.extend_from_slice(body);
        req.extend_from_slice(&checksum(body).to_le_bytes());
        let mut ok = false;
        for _ in 0..READ_RETRIES {
            port.discard_input();
            if !port.send(&req) {
                continue;
            }
            let acked = recv_packet(port, t.data_ms, t.idle_ms).is_ok_and(|p| {
                p.cmd == CMD_WRITE_DATA && p.data[0] == XG_ERR_SUCCESS
            });
            if acked {
                ok = true;
                break;
            }
        }
        if !ok {
            return Err(VeinError::ReadFail);
        }
    }
    Ok(())
}

/// ID `id` で 1 回照合する (接続済みであること。`0` は 1:N)。当たれば当たった ID
/// (`bData[1..5]` LE)、不一致 (`01 0C`) は `None`。非対応 (`01 10`) は
/// [`VeinError::Unsupported`]、他の失敗コードは [`VeinError::Rc`]
fn verify(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Option<u32>, VeinError> {
    // `VEIN CANCEL`: 送る前なら送らない。送った後は止める命令が無いので、結果を受けてから捨てる
    if port.canceled() {
        return Err(VeinError::Canceled);
    }
    let p = send_and_await_final(port, t, CMD_VERIFY, &id.to_le_bytes(), on_prompt)?;
    if port.canceled() {
        return Err(VeinError::Canceled);
    }
    match (p.data[0], p.data[1]) {
        (XG_ERR_SUCCESS, _) => Ok(Some(u32::from_le_bytes([p.data[1], p.data[2], p.data[3], p.data[4]]))),
        (XG_ERR_FAIL, XG_ERR_VERIFY) => Ok(None),
        (XG_ERR_FAIL, XG_ERR_NO_SUPPORT) => Err(VeinError::Unsupported),
        (XG_ERR_FAIL, code) => Err(VeinError::Rc(code)),
        (other, _) => Err(VeinError::Rc(other)),
    }
}

/// 本番の登録 (`VEIN ENROLL <id> [<本数>]`): 接続 → ID を空けてテンプレート `templates` 本
/// (既定 [`ENROLL_TEMPLATES_PRODUCTION`]) を撮って登録 → 登録データ (記録全体) を読んで返す。
/// 撮影の 2 枚目以降は [`Prompt::Replace`] を `on_prompt` へ渡す。登録の後の確認の照合はしない
/// (同じ指かはモジュールが撮影ごとに見る、`01 09`)。
///
/// 登録の後で読み出しに失敗したら ID を消してから返す — 渡せない登録をモジュールに残さない
pub fn enroll(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    templates: u8,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Vec<u8>, VeinError> {
    connect(port, t)?;
    enroll_id(port, t, id, templates, on_prompt)?;
    let got = read_enroll(port, t, id);
    if got.is_err() {
        let _ = exchange(port, t, CMD_CLEAR_ENROLL, &id.to_le_bytes());
    }
    got
}


/// `VEIN ENROLL` の成功の行: 記録を [`RECORD_LINE_MAX`] バイトずつ
/// `VEIN RECORD <id> <offset> <大文字 16 進>` にし、最後に `VEIN RECORD <id> END <総バイト数>`
pub fn record_lines(id: u32, record: &[u8]) -> Vec<String> {
    use core::fmt::Write;
    let mut lines: Vec<String> = record
        .chunks(RECORD_LINE_MAX)
        .enumerate()
        .map(|(i, part)| {
            let mut s = format!("VEIN RECORD {id} {} ", i * RECORD_LINE_MAX);
            for b in part {
                let _ = write!(s, "{b:02X}");
            }
            s
        })
        .collect();
    lines.push(format!("VEIN RECORD {id} END {}", record.len()));
    lines
}

/// 照合の前に、指が置かれたのを見てから待つ時間 (ミリ秒)。触れた瞬間に撮ると置ききる前になり、
/// 点数の付かない落ち方が増えた (ippoan/alc-app#436 の実測)。
/// 2026-12 に 100 へ縮めた (ippoan/alc-app#813) が、静脈の層が候補を出さない不一致 (`FV=0`) が
/// 増えたため一時的に 200 へ戻す (2026-12-10、Refs #352)。`VEIN CAPLOG` で撮影の明るさを見て決め直す
pub const IDENTIFY_SETTLE_MS: u32 = 200;
/// 指が置かれるのを待つ間の問い合わせ間隔 (ミリ秒)
pub const SETTLE_POLL_MS: u32 = 50;

/// 照合の前: 指の状態を問い合わせ、「有る」を見たら [`IDENTIFY_SETTLE_MS`] 待つ。
/// 来なければ `t.finger_ms` ほどで諦める。非対応・失敗のときは待たない
/// (どちらも続く VERIFY がモジュールの指待ちで受ける)。
///
/// 問い合わせのたびに `VEIN CANCEL` ([`Port::canceled`]) を見て、立っていれば [`VeinError::Canceled`]
fn settle_finger(port: &mut dyn Port, t: &Timeouts) -> Result<(), VeinError> {
    for _ in 0..=t.finger_ms / SETTLE_POLL_MS {
        if port.canceled() {
            return Err(VeinError::Canceled);
        }
        match finger_state(port, t) {
            FingerReply::Present => {
                port.pause(IDENTIFY_SETTLE_MS);
                break;
            }
            FingerReply::Absent => port.pause(SETTLE_POLL_MS),
            FingerReply::Unsupported | FingerReply::Failed(_) => break,
        }
    }
    Ok(())
}

/// 本番の照合 (`VEIN IDENTIFY`): 接続 → 指が置ききるのを待つ → 1:N 照合 (VERIFY 0)。
/// 当たった ID か不一致 (`None`)
pub fn identify(
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Option<u32>, VeinError> {
    verify_settled(port, t, 0, on_prompt)
}

/// [`capture_identify`] の結果: (撮った記録, 当たった ID, 照合の直後に読んだ動作記録)
pub type KeepCapture = (Vec<u8>, Option<u32>, Option<String>);

/// 本番の「撮って照合」(`VEIN IDENTIFY KEEP`): 接続 → 重複登録の検査を読み、入っていれば切る → 作業用 ID
/// ([`SCRATCH_ID`]) に 1 本撮る → 読み出す → 作業用 ID を消す → **指を離させずに** 1:N 照合 (VERIFY 0) →
/// 重複登録の検査を元に戻す (途中で失敗しても戻す) → 動作記録を読む。返すのは (撮った記録, 当たった ID, 動作記録)。
///
/// - 撮影は置かれている指をそのまま撮る (2026-11-03 実機: 乗っている指から 1.0 秒)。照合は乗ったままの指を撮る
///   (同 0.6 秒)。撮影と照合の間に別の命令 (読み出し・消去) を挟む — 挟まないと照合が次の置き直しを待つ
/// - 重複登録の検査を切るのは、本人の記録がモジュールに入っていると撮影が `0A` (重複) で捨てられるため
/// - 作業用 ID は照合の前に消す — 残すと照合が撮ったばかりの写しに当たる (同日の実機で再現)
/// - **途中の「離して」(`Prompt::Release`) は `on_prompt` へ渡さない** (端末は離してを鳴らすので、照合の前に指が
///   離れる)。当たったときだけ最後に 1 回渡す。外れたときに何を鳴らすかはホストが決める
/// - 指紋互換の層だけで当たった回 ([`fp_hit`]) は外れと同じで「離して」を渡さない。そのため動作記録は
///   「離して」の前にここで読む (Refs ippoan/alc-app#861)
pub fn capture_identify(
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<KeepCapture, VeinError> {
    connect(port, t)?;
    let info = exchange(port, t, CMD_GET_SYSTEM_INFO, &[])?;
    setting_ok(&info)?;
    let dup = info.data[SYSINFO_DUP_CHECK_AT];
    if dup != 0 {
        setting_ok(&exchange(port, t, CMD_SET_DUP_CHECK, &[0])?)?;
    }
    let mut quiet = |p: Prompt| {
        if p != Prompt::Release {
            on_prompt(p)
        }
    };
    let got = capture_then_identify(port, t, &mut quiet);
    if dup != 0 {
        let _ = exchange(port, t, CMD_SET_DUP_CHECK, &[dup]);
    }
    let (record, hit) = got?;
    let log = read_match_log(port, t);
    if accepted_hit(hit, log.as_deref()).is_some() {
        on_prompt(Prompt::Release);
    }
    Ok((record, hit, log))
}

/// [`capture_identify`] の本体 (重複登録の検査を切った後)。作業用 ID は読み出しの成否にかかわらず照合の前に消す
fn capture_then_identify(
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<(Vec<u8>, Option<u32>), VeinError> {
    enroll_id(port, t, SCRATCH_ID, 1, on_prompt)?;
    let record = read_fresh_record(port, t, SCRATCH_ID);
    let _ = exchange(port, t, CMD_CLEAR_ENROLL, &SCRATCH_ID.to_le_bytes());
    let record = record?;
    let hit = verify(port, t, 0, on_prompt)?;
    Ok((record, hit))
}

/// [`identify_keep_late`] の後ろの撮影で、指を待つ上限 (ミリ秒)。照合の直後で指は乗っているはずなので短く —
/// 離れていたら撮らずに諦め、次の人の照合を待たせない
pub const KEEP_LATE_FINGER_MS: u32 = 2_000;

/// 本番の「照合を先、撮影を後ろ」(`VEIN IDENTIFY KEEP LATE`)。[`capture_identify`] の逆順で、利用者が待つ区間を
/// 素の [`identify`] と同じにする (KEEP は撮影 → 照合の順なので、撮影ぶん約 2 秒が結果の前に乗っていた。2026-11-11 実測)。
///
/// 接続 → 指が置ききるのを待つ → 重複登録の検査を読み、入っていれば切る → 1:N 照合 (VERIFY 0) → 動作記録を読む →
/// **結果の行をここで `emit` する** → (当たった回だけ) 指がまだ乗っていれば作業用 ID に 1 本撮る → 撮れた合図で
/// 「離して」 → 先頭を読む → 作業用 ID を消す → 重複登録の検査を戻す → `VEIN RECORD 1 …` と `VEIN KEEP DONE` /
/// `VEIN KEEP SKIP <理由>`。
///
/// - 行は出せた順に `emit` へ渡す。結果が `VEIN IDENTIFIED` なら、その後に必ず `KEEP DONE` か `KEEP SKIP` が 1 行続く。
///   `VEIN NOMATCH` と `ERR VEIN` の後には何も続かない (外れた回は撮らない)。指紋互換の層だけで当たった回 ([`fp_hit`]) も
///   `VEIN NOMATCH FPHIT=<id> …` で外れと同じ (撮らず、「離して」も渡さない)
/// - 照合の前に `VEIN CAPLOG` (照合の撮影の明るさ) を出す (動作記録に照合の撮影の行が読めたときだけ)
/// - 照合の途中の「離して」は渡さない。当たったら後ろの撮影でモジュールが撮れた合図を返した時点で 1 回だけ渡す
///   (撮る前に指が離れないように。読み出し・消去・重複の戻しはその後ろなので利用者を待たせない)。撮れずに終わった回
///   (指が無い・撮影の失敗) は撮影を諦めた後に 1 回渡す。撮れた合図の後に失敗した回は鳴らし直さない
/// - 後ろの撮影の途中経過 (置いて・撮り直し) は鳴らさない。指を待つのは [`KEEP_LATE_FINGER_MS`] まで
/// - **実機で未確認**: 照合の直後に、乗ったままの指を ENROLL が撮るか (今の KEEP は撮影 → 照合の向きでしか確かめていない)。
///   撮れなければ `KEEP SKIP` が続くだけで、結果の行には影響しない
pub fn identify_keep_late(port: &mut dyn Port, t: &Timeouts, on_prompt: &mut dyn FnMut(Prompt), emit: &mut dyn FnMut(String)) {
    let mut dup = 0u8;
    let head = (|| {
        connect(port, t)?;
        settle_finger(port, t)?;
        let info = exchange(port, t, CMD_GET_SYSTEM_INFO, &[])?;
        setting_ok(&info)?;
        dup = info.data[SYSINFO_DUP_CHECK_AT];
        if dup != 0 {
            setting_ok(&exchange(port, t, CMD_SET_DUP_CHECK, &[0])?)?;
        }
        verify(port, t, 0, &mut |p| {
            if p != Prompt::Release {
                on_prompt(p)
            }
        })
    })();
    let restore_dup = |port: &mut dyn Port| {
        if dup != 0 {
            let _ = exchange(port, t, CMD_SET_DUP_CHECK, &[dup]);
        }
    };
    let hit = match head {
        Ok(hit) => hit,
        Err(e) => {
            restore_dup(port);
            emit(err_line(e));
            return;
        }
    };
    let log = read_match_log(port, t);
    for line in verify_caplog(log.as_deref()) {
        emit(line);
    }
    for line in match_lines(hit, log.as_deref(), identify_line) {
        emit(line);
    }
    if accepted_hit(hit, log.as_deref()).is_none() {
        restore_dup(port);
        return;
    }
    let (late, released) = keep_late_capture(port, t, on_prompt);
    if !released {
        on_prompt(Prompt::Release);
    }
    restore_dup(port);
    match late {
        Ok(record) => {
            for line in record_lines(SCRATCH_ID, &record) {
                emit(line);
            }
            emit("VEIN KEEP DONE".into());
        }
        Err(reason) => emit(format!("VEIN KEEP SKIP {reason}")),
    }
}

/// [`identify_keep_late`] の後ろの撮影: 指が乗っているのを見てから作業用 ID に 1 本撮り、先頭を読んで作業用 ID を消す。
/// 撮らなかった・撮れなかった理由 (`NO_FINGER` / `ERR VEIN` と同じ理由) を返す。
///
/// モジュールが撮れた合図 (「離して」) を返したら、その場で `on_prompt` へ 1 回だけ渡す (読み出し・消去を待たせない)。
/// 渡したかどうかを併せて返す (渡していなければ呼び出し側が鳴らす)
fn keep_late_capture(
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> (Result<Vec<u8>, String>, bool) {
    match finger_state(port, t) {
        FingerReply::Absent => return (Err(VeinError::NoFinger.reason()), false),
        FingerReply::Failed(e) => return (Err(e.reason()), false),
        FingerReply::Present | FingerReply::Unsupported => {}
    }
    let quick = Timeouts { finger_ms: KEEP_LATE_FINGER_MS, ..*t };
    let mut released = false;
    let got = enroll_id(port, &quick, SCRATCH_ID, 1, &mut |p| {
        if p == Prompt::Release && !released {
            released = true;
            on_prompt(Prompt::Release);
        }
    })
    .and_then(|()| read_fresh_record(port, t, SCRATCH_ID));
    let _ = exchange(port, t, CMD_CLEAR_ENROLL, &SCRATCH_ID.to_le_bytes());
    (got.map_err(|e| e.reason()), released)
}

/// 本番の 1:1 照合 (`VEIN VERIFY <id>`): [`identify`] と同じ手順で VERIFY <id>
pub fn verify_id(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Option<u32>, VeinError> {
    verify_settled(port, t, id, on_prompt)
}

fn verify_settled(
    port: &mut dyn Port,
    t: &Timeouts,
    id: u32,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Result<Option<u32>, VeinError> {
    connect(port, t)?;
    settle_finger(port, t)?;
    verify(port, t, id, on_prompt)
}

/// 照合が通った経路
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchVia {
    /// 静脈 (FV)
    Fv,
    /// 指紋互換 (FP)。FV の点数が 0 でも FP で通ることがある
    Fp,
}

/// 動作記録から読んだ、直近の照合の点数
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchScore {
    /// `<id>->A:<id>, <n>,<点数>` の点数 (規則 A・C。E など点数の位置が分からない形は 0)
    pub score: u32,
    /// `USER:<id>, th[s0, s1, s2]` の 3 つ。**どれが合否かは未確定** (`TH=` には真ん中を出す)。静脈が不一致なら 0, 0, 0
    pub th: [u32; 3],
    pub via: MatchVia,
    /// 当たった ID の静脈の行の規則 (`->A:` / `->C:` / `->E:` の文字)。静脈の行が無ければ `None`
    pub rule: Option<char>,
    /// `PS_Search OK:FV=<id>(..),FP=<id>` の 2 つ (静脈の層・指紋互換の層がそれぞれ当てた ID、0 = 当てていない)。
    /// 行が無い (`PS_Search FAIL`) なら `None`。**2 つが違えば取り違えの手がかり** (2026-11-10 実機: 静脈は 10、指紋互換は 12 で 12 を返した)
    pub layers: Option<(u32, u32)>,
    /// 静脈の層が当たった ID と違う ID を当てたとき、その ID の静脈の点数 (読めなければ `None`)
    pub fv_score: Option<u32>,
}

impl MatchScore {
    /// ` SCORE=<n> TH=<s1> VIA=FV|FP THS=<s0>,<s1>,<s2>` (先頭に空白。応答行の後ろに付ける)。
    /// 3 段のどれで合否を決めているかは未確定 (実機で 68 点が th[57, 67, 78] で静脈で通った) ので、`TH` は真ん中
    fn suffix(&self) -> String {
        let via = match self.via {
            MatchVia::Fv => "FV",
            MatchVia::Fp => "FP",
        };
        let [a, b, c] = self.th;
        let mut s = format!(" SCORE={} TH={b} VIA={via} THS={a},{b},{c}", self.score);
        if let Some(r) = self.rule {
            s.push_str(&format!(" RULE={r}"));
        }
        if let Some((fv, fp)) = self.layers {
            s.push_str(&format!(" FV={fv} FP={fp}"));
        }
        if let Some(n) = self.fv_score {
            s.push_str(&format!(" FVSCORE={n}"));
        }
        s
    }
}

fn parse_u32(s: &str) -> Option<u32> {
    s.trim().parse().ok()
}

/// `s` の先頭の数字の並び (符号なし)。数字で始まらなければ `None`
fn leading_u32(s: &str) -> Option<u32> {
    let s = s.trim_start();
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s[..end].parse().ok()
}

/// 行の `key` の直後の数字 (`FV=12` → 12)。`-1` などの数字でないものは `None`
fn field_after(line: &str, key: &str) -> Option<u32> {
    leading_u32(&line[line.find(key)? + key.len()..])
}

/// 静脈の行 `->X:<id>, …` の規則の文字 `X` (英大文字 1 字) と、`:` より後ろ。無ければ `None`。
/// 実機の規則は A (`<n>,<t0>,<t1>,<t2>,<点数>[,<1>]`)・C (A と同じ並び)・E (`[t0.t1.t2], <n>, <n>`) を見た (2026-11-10)
fn rule_line(line: &str) -> Option<(char, &str)> {
    let at = line.find("->")?;
    let rest = &line[at + 2..];
    let mut chars = rest.chars();
    let rule = chars.next().filter(|c| c.is_ascii_uppercase())?;
    (chars.next() == Some(':')).then_some((rule, &rest[2..]))
}

/// 静脈の行のうち ID が `id` のものの規則の文字
fn rule_of(line: &str, id: u32) -> Option<char> {
    let (rule, rest) = rule_line(line)?;
    (leading_u32(rest) == Some(id)).then_some(rule)
}

/// 静脈の行 → 点数。ID の後ろの 5 つ目 (`<n>,<t0>,<t1>,<t2>,<点数>`)。1:1 は
/// `1:1->A:<id>, <n>,<t0>,<t1>,<t2>,<点数>`、1:N は `1:N->A:<id>, <n>,<t0>,<t1>,<t2>,<点数>,<1>` と
/// 点数の後ろにもう 1 つ付くので、最後のフィールドではなく位置で取る (実機 2026-10-31)。規則 C も同じ並び。
/// E は並びが違い点数の位置が分からないので読まない (`None`)
fn score_of(line: &str, id: u32) -> Option<u32> {
    let (rule, rest) = rule_line(line)?;
    matches!(rule, 'A' | 'C').then_some(())?;
    let mut fields = rest.split(',');
    (leading_u32(fields.next()?) == Some(id)).then_some(())?;
    parse_u32(fields.nth(4)?)
}

/// `PS_Search OK:FV=<id>(..),FP=<id>` → (静脈の層の ID, 指紋互換の層の ID)。`-1` など数字でないものは 0
fn layers_of(line: &str) -> Option<(u32, u32)> {
    line.contains("PS_Search OK:").then_some(())?;
    Some((field_after(line, "FV=").unwrap_or(0), field_after(line, "FP=").unwrap_or(0)))
}

/// `USER:<id>, th[s0, s1, s2]` → 3 つ
fn th_of(line: &str, id: u32) -> Option<[u32; 3]> {
    let rest = &line[line.find("USER:")? + 5..];
    (leading_u32(rest) == Some(id)).then_some(())?;
    let inner = &rest[rest.find("th[")? + 3..];
    let mut v = inner[..inner.find(']')?].split(',').map(parse_u32);
    let th = [v.next()??, v.next()??, v.next()??];
    v.next().is_none().then_some(th)
}

/// `PS_Search OK:FV=<id>,FP=<id>` → 通った経路 (FV が当たった ID と同じなら FV、FP だけが同じなら FP)
fn via_of(line: &str, id: u32) -> Option<MatchVia> {
    line.contains("PS_Search OK:").then_some(())?;
    if field_after(line, "FV=") == Some(id) {
        Some(MatchVia::Fv)
    } else if field_after(line, "FP=") == Some(id) {
        Some(MatchVia::Fp)
    } else {
        None
    }
}

/// 記録の中で照合 1 回ぶんの塊が始まる行 (撮影した特徴量を作った行)。この行より後が最後の照合。
/// 撮影が失敗して `PS_GenChar OK` が書かれなかった回は前の塊を拾わない (#390、2026-12-12 測定台)
const MATCH_BLOCK_START: &str = "PS_GenChar OK";
/// 撮影 1 回の最初の行。照合の区切り ([`MATCH_BLOCK_START`]) がこれより前なら、その照合は特徴量を作れていない
const CAPTURE_START: &str = "0-Gray:";

/// 最後の照合の塊の始まり (最後の [`MATCH_BLOCK_START`] の行の index)。区切りが無い、またはその後に撮影
/// ([`CAPTURE_START`]) がある (後の撮影が失敗して新しい塊が無い) なら `None`
fn match_block_start(all: &[&str]) -> Option<usize> {
    let start = all.iter().rposition(|l| l.contains(MATCH_BLOCK_START))?;
    (!all[start + 1..].iter().any(|l| l.contains(CAPTURE_START))).then_some(start)
}

/// モジュールの動作記録 (文字) から、当たった ID `id` の**最後の**照合の点数を読む。
///
/// 記録は起動からの追記なので、最後の `PS_GenChar OK` の行より後 (最後の照合の塊) だけを見る
/// (塊の外を見ると、静脈が不一致で `->A:` の行が出なかった回に前の回の点数を拾う)。実機の塊:
/// - 静脈で一致: `Match.User:<id>, 0` / `1:1->A:<id>, <n>,<t0>,<t1>,<t2>,<点数>` /
///   `PS_Search OK:FV=<id>(<id>),FP=<id>` / `USER:<id>, th[t0, t1, t2], ...`
/// - 指紋互換だけで一致: `->A:` の行が無く、`PS_Search OK:FV=0(0),FP=<id>` / `USER:<id>, th[0, 0, 0], ...`
///
/// 点数は塊の `->A:` の行の ID の後ろの 5 つ目 (無ければ 0 = 静脈は不一致)。閾値は塊の `USER:` の行。
/// 経路は塊の `PS_Search OK:` の行 (無ければ点数 >= t1 で FV)。塊が無い・閾値が読めなければ `None`
pub fn parse_match_log(text: &str, id: u32) -> Option<MatchScore> {
    let block = last_match_block(text)?;
    let score = block.iter().rev().find_map(|l| score_of(l, id)).unwrap_or(0);
    let th = block.iter().rev().find_map(|l| th_of(l, id))?;
    let rule = block.iter().rev().find_map(|l| rule_of(l, id));
    // 指紋互換の層が外れた (`PS_Search FAIL`) のに当たったなら静脈で通った (点数が読めない規則 E の回、2026-11-10 実機)
    let fp_failed = block.iter().any(|l| l.contains("PS_Search FAIL"));
    let via = block
        .iter()
        .rev()
        .find_map(|l| via_of(l, id))
        .unwrap_or(if fp_failed || score >= th[1] { MatchVia::Fv } else { MatchVia::Fp });
    let layers = block.iter().rev().find_map(|l| layers_of(l));
    let fv_score = layers
        .map(|(fv, _)| fv)
        .filter(|&fv| fv != 0 && fv != id)
        .and_then(|fv| block.iter().rev().find_map(|l| score_of(l, fv)));
    Some(MatchScore { score, th, via, rule, layers, fv_score })
}

/// 不一致だった照合の塊で、静脈の点数が付いた候補のうち最も高いもの (`->A:` の行。どの ID でも)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissBest {
    pub id: u32,
    pub score: u32,
    /// `->A:` の行の点数の前の 3 つ (当たった回の `USER:` の `th[..]` と同じ値が並ぶ)
    pub th: [u32; 3],
}

/// 不一致の応答に付ける点数。塊はあったが静脈の点数が 1 つも付かなかったなら `best` は `None`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissScore {
    pub best: Option<MissBest>,
}

impl MissScore {
    /// ` BEST=<id> SCORE=<n> THS=<s0>,<s1>,<s2>` / ` SCORE=0` (点数の段階まで進まなかった)
    fn suffix(&self) -> String {
        match self.best {
            Some(MissBest { id, score, th: [a, b, c] }) => format!(" BEST={id} SCORE={score} THS={a},{b},{c}"),
            None => " SCORE=0".into(),
        }
    }
}

/// `->A:<id>, <n>,<t0>,<t1>,<t2>,<点数>` → 候補 1 つ (読めない行は `None`)
fn candidate_of(line: &str) -> Option<MissBest> {
    let (rule, rest) = rule_line(line)?;
    matches!(rule, 'A' | 'C').then_some(())?;
    let mut fields = rest.split(',');
    let id = leading_u32(fields.next()?)?;
    fields.next()?;
    let th = [parse_u32(fields.next()?)?, parse_u32(fields.next()?)?, parse_u32(fields.next()?)?];
    let score = parse_u32(fields.next()?)?;
    Some(MissBest { id, score, th })
}

/// 最後の照合の塊 (最後の `PS_GenChar OK` の行より後) の行。塊が無ければ `None`。
/// 撮影が失敗して `PS_GenChar OK` が書かれなかった回は前の塊を拾わない (#390、2026-12-12 測定台)
fn last_match_block(text: &str) -> Option<Vec<&str>> {
    let all: Vec<&str> = text.split(['\n', '\r', '\0']).collect();
    let start = match_block_start(&all)?;
    Some(all[start + 1..].iter().copied().filter(|l| !l.trim().is_empty()).collect())
}

/// 不一致だった照合の、最後の塊の点数を読む ([`parse_match_log`] の不一致版)。塊が無ければ `None`。
/// 不一致の塊の形は実機で確かめきれていないので、`->A:` の行をどの ID でも拾い、最も点数の高いものを出す
pub fn parse_miss_log(text: &str) -> Option<MissScore> {
    let block = last_match_block(text)?;
    let best = block.iter().filter_map(|l| candidate_of(l)).max_by_key(|c| c.score);
    Some(MissScore { best })
}

/// [`match_log_line`] の本文の上限 (文字数)
pub const MATCH_LOG_LINE_MAX: usize = 400;

/// `VEIN MATCHLOG <最後の塊の行を ` | ` でつないだもの>` (表示できる ASCII だけ、[`MATCH_LOG_LINE_MAX`] で切る)。
/// 照合の応答の前に、当たり外れに関係なく出す (塊の形と学習の書き込みを後から読むため)。塊が無ければ `None`
pub fn match_log_line(text: &str) -> Option<String> {
    let block = last_match_block(text)?;
    let body: String = block
        .iter()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(MATCH_LOG_LINE_MAX)
        .collect();
    Some(format!("VEIN MATCHLOG {body}"))
}

/// `VEIN WRITELOG <id> <書き込みの塊の行を ` | ` でつないだもの>`: 書き込みの後の動作記録の塊。モジュールが断った理由
/// (`AES:checksum` / `ret = 3`) は動作記録にしか出ないので、端末のログに残すため (#390、2026-12-12 測定台)。
/// 塊は最後の `U:<id>,` の行から末尾まで (`CONNECT[` の行と空行は除く)。表示できる ASCII だけ、
/// [`MATCH_LOG_LINE_MAX`] で切る (先頭を残す)。`U:<id>,` の行が無ければ `None`。
/// 行頭を `VEIN SYNC` にしない (alc-app は `VEIN SYNC WRITTEN <id> ` の前方一致で応答を待つ)。本文に `ERR VEIN` が
/// 入ると alc-app の arbiter (`useSerialArbiter.ts` の `indexOf(errPrefix)`) が失敗と読む (動作記録の実物には出ない)
pub fn write_log_line(id: u32, text: &str) -> Option<String> {
    let all: Vec<&str> = text.split(['\n', '\r', '\0']).collect();
    let mark = format!("U:{id},");
    let start = all.iter().rposition(|l| l.trim().starts_with(&mark))?;
    let body = log_body(all[start..].iter().copied().filter(|l| !l.contains("CONNECT[")));
    Some(format!("VEIN WRITELOG {id} {}", body.chars().take(MATCH_LOG_LINE_MAX).collect::<String>()))
}

/// 行を trim して空行を除き、` | ` でつなぎ、表示できる ASCII だけにしたもの (長さは切らない)
fn log_body<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    lines
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect()
}

/// `VEIN IDENTIFY KEEP` が始まった印 (重複登録の検査を切った行。元から切れていれば作業用 ID を撮り始めた行)
const KEEP_BLOCK_STARTS: [&str; 2] = ["Set DuCheck:0", "UserId 1,"];
/// [`capture_log_line`] に残す行 (撮影 1 枚ごとの明るさ・赤外・露出・指の検知・特徴量の作成)。
/// 露出 (`++Expose: <値>`) は撮り直しのたびにモジュールが上げ、次の撮影に引き継ぐ。1 枚で撮れた回の後は
/// 低い値に戻るので、撮影の明暗が 1 回おきに入れ替わる (2026-12-11 の測定台の実測)。
/// ほかに、今まで端末のログのどこにも載っていなかった撮影まわりの行も残す: `bH=` / `bL=` (撮影の終わりに出る
/// 明るすぎ・暗すぎの印と推定)、`WaitFinger timeout` (指を待ちきれずに諦めた)、`error!#` (撮影の失敗)、
/// `RECV PACKET TIMEOUT` (端末との通信の途切れ)
const CAPTURE_LOG_KEYS: [&str; 11] = [
    "Gray",
    "Ir",
    "Expose",
    "bH=",
    "bL=",
    "CHECK FINGER",
    "WaitFinger",
    "error!",
    "RECV PACKET",
    "lineW",
    "XG_Create",
];

/// `VEIN CAPLOG <撮影の行を ` | ` でつないだもの>`: `VEIN IDENTIFY KEEP` の 2 回の撮影 (作業用 ID への 1 本と照合) の
/// 明るさ (`Gray`)・赤外 (`Ir`) などの行。KEEP が始まった印 ([`KEEP_BLOCK_STARTS`]) より後だけを見る
/// ([`match_log_line`] の塊は照合の特徴量を作った後からなので、撮影の行が入らない)。
/// 外れたのが撮影の暗さか照合かを、当たった回と比べて読むため。印も撮影の行も無ければ `None`
pub fn capture_log_line(text: &str) -> Option<String> {
    let all: Vec<&str> = text.split(['\n', '\r', '\0']).collect();
    let start = KEEP_BLOCK_STARTS.iter().find_map(|m| all.iter().rposition(|l| l.contains(m)))?;
    caplog_of(&all[start + 1..])
}

/// [`identify_keep_late`] の照合の撮影の前の区切り (接続・重複登録の検査を切った行・前の照合の終わりの行)
const VERIFY_CAPTURE_STARTS: [&str; 4] = ["CONNECT[", "Set DuCheck", "USER:", "MS:"];

/// `VEIN CAPLOG …` の照合版: 最後の照合の塊 ([`MATCH_BLOCK_START`]) の直前にある、その照合の撮影の行。
/// 撮影の行の始まりは、その前の区切り ([`VERIFY_CAPTURE_STARTS`]) の次の行から。区切りが無ければ `None`
/// (前の回の行を混ぜないため)。
/// 撮影が失敗して `PS_GenChar OK` が書かれなかった回は前の塊を拾わず、失敗した撮影 (最後の区切りの後の最初の
/// [`CAPTURE_START`] から末尾まで) を出す (#390、2026-12-12 測定台)
pub fn verify_capture_log_line(text: &str) -> Option<String> {
    let all: Vec<&str> = text.split(['\n', '\r', '\0']).collect();
    let Some(end) = match_block_start(&all) else {
        let last = all.iter().rposition(|l| l.contains(MATCH_BLOCK_START))?;
        let first = last + all[last..].iter().position(|l| l.contains(CAPTURE_START))?;
        return caplog_of(&all[first..]);
    };
    let start = all[..end].iter().rposition(|l| VERIFY_CAPTURE_STARTS.iter().any(|m| l.contains(m)))?;
    caplog_of(&all[start + 1..end])
}

/// 素の照合 (`VEIN IDENTIFY` / `VEIN VERIFY <id>`、待機中の `VEIN AUTO` も) の結果の前に出す
/// `VEIN CAPLOG` ([`verify_capture_log_line`])。当たっても外れても出す — 外れが撮影の暗さ・指の浅さか、
/// 照合かを当たった回と比べて読むため (KEEP / KEEP LATE だけが出していて、AUTO とやり直しの回が抜けていた)
fn verify_caplog(log: Option<&str>) -> Vec<String> {
    log.and_then(verify_capture_log_line).into_iter().collect()
}

/// `VEIN CAPLOG …` の登録版: 最後に ID `id` を撮り始めた行 (`UserId <id>,`) より後の撮影の行。撮り直しが続くと長く
/// なるので、[`MATCH_LOG_LINE_MAX`] を超えたら**後ろ** (最後の撮影の側) を残す。印も撮影の行も無ければ `None`
pub fn enroll_capture_log_line(text: &str, id: u32) -> Option<String> {
    let all: Vec<&str> = text.split(['\n', '\r', '\0']).collect();
    let mark = format!("UserId {id},");
    let start = all.iter().rposition(|l| l.contains(&mark))?;
    caplog_body(&all[start + 1..]).map(|body| {
        let skip = body.chars().count().saturating_sub(MATCH_LOG_LINE_MAX);
        format!("VEIN CAPLOG {}", body.chars().skip(skip).collect::<String>())
    })
}

/// `VEIN ENROLL` の後に動作記録を読み、その回の撮影の明るさ ([`enroll_capture_log_line`]) を返す。
/// モジュールが応答しなかった回 (無い・時間切れ・壊れた応答) は読まない (待ちを足さない)。読めなければ空
fn enroll_caplog(port: &mut dyn Port, t: &Timeouts, id: u32, got: &Result<Vec<u8>, VeinError>) -> Vec<String> {
    if matches!(got, Err(VeinError::NoModule | VeinError::Timeout | VeinError::ReadFail)) {
        return Vec::new();
    }
    read_match_log(port, t).and_then(|log| enroll_capture_log_line(&log, id)).into_iter().collect()
}

/// 撮影の行 ([`CAPTURE_LOG_KEYS`]) だけを ` | ` でつないだ `VEIN CAPLOG …`。1 行も無ければ `None`
fn caplog_of(lines: &[&str]) -> Option<String> {
    caplog_body(lines).map(|body| format!("VEIN CAPLOG {}", body.chars().take(MATCH_LOG_LINE_MAX).collect::<String>()))
}

/// 撮影の行 ([`CAPTURE_LOG_KEYS`]) だけを ` | ` でつなぎ、表示できる ASCII だけにしたもの (長さは切らない)
fn caplog_body(lines: &[&str]) -> Option<String> {
    let body = log_body(lines.iter().copied().filter(|l| CAPTURE_LOG_KEYS.iter().any(|k| l.contains(k))));
    (!body.is_empty()).then_some(body)
}

/// 動作記録 (GET_DEBUG → READ_DATA 種別 0x26) を読む。接続済みであること
fn read_debug_log(port: &mut dyn Port, t: &Timeouts) -> Result<Vec<u8>, VeinError> {
    let p = exchange(port, t, CMD_GET_DEBUG, &[])?;
    if p.data[0] != XG_ERR_SUCCESS {
        return Err(VeinError::Rc(p.data[1]));
    }
    let size = usize::from(p.data[1]) + usize::from(p.data[2]) * 256;
    if !(1..=DEBUG_LOG_MAX).contains(&size) {
        return Err(VeinError::ReadFail);
    }
    read_data(port, t, CMD_GET_DEBUG, size)
}

/// 照合の直後 (当たっても外れても) に動作記録を読む。**付け足しなので何があっても `None`**
/// (時間切れ・壊れた応答) — 応答は点数なしの今までの行のまま。待ちは [`DEBUG_READ_MS`] に縮め、
/// 失敗したら入力を捨てて次の照合に残さない
fn read_match_log(port: &mut dyn Port, t: &Timeouts) -> Option<String> {
    let quick = Timeouts { connect_ms: DEBUG_READ_MS, data_ms: DEBUG_READ_MS, ..*t };
    let text = read_debug_log(port, &quick).ok().map(|raw| String::from_utf8_lossy(&raw).into_owned());
    if text.is_none() {
        port.discard_input();
    }
    text
}

/// 照合 1 回の応答の行。`log` は直後に読んだ動作記録 (読めなければ `None`)、`line` は応答の行を組む関数
/// ([`identify_line`] / [`verify_line`])。当たりは点数 ([`parse_match_log`]) を、不一致は `VEIN NOMATCH` の
/// 後ろに点数 ([`parse_miss_log`]) を付ける。動作記録が読めた回は当たり外れに関係なく、その前に
/// [`match_log_line`] を出す — 静脈で当たった回も、モジュールが当たった枠の学習記録に書き足した跡
/// (`2-NO:<n>` / `WriteUpdate:`) を後から読むため (Refs ippoan/alc-app#813)。
/// 指紋互換の層だけで当たった回 ([`fp_hit`]) は不一致として `VEIN NOMATCH FPHIT=<id>` に当たりと同じ点数を付ける
fn match_lines(hit: Option<u32>, log: Option<&str>, line: impl Fn(Option<u32>, Option<MatchScore>) -> String) -> Vec<String> {
    let mut lines = Vec::new();
    lines.extend(log.and_then(match_log_line));
    lines.push(match fp_hit(hit, log) {
        Some((id, score)) => format!("VEIN NOMATCH FPHIT={id}{}", score.suffix()),
        None => {
            let score = hit.zip(log).and_then(|(id, l)| parse_match_log(l, id));
            let miss = hit.is_none().then(|| log.and_then(parse_miss_log)).flatten();
            format!("{}{}", line(hit, score), miss.map(|m| m.suffix()).unwrap_or_default())
        }
    });
    lines
}

/// モジュールが当てた `hit` が、動作記録 `log` で**指紋互換の層だけで通った** (`VIA=FP`) なら、その ID と点数。
/// この回は不一致として扱う — 指紋互換の当たりは静脈の点数が 0 で、取り違えの疑いが強い (2026-12-09 本番で別人と
/// 取り違え。Refs ippoan/alc-app#861)。動作記録が読めない・経路が分からない回は `None` (今までどおり当たり)
fn fp_hit(hit: Option<u32>, log: Option<&str>) -> Option<(u32, MatchScore)> {
    let id = hit?;
    let score = parse_match_log(log?, id)?;
    (score.via == MatchVia::Fp).then_some((id, score))
}

/// 当たりとして扱う ID ([`fp_hit`] の回は外れ)
fn accepted_hit(hit: Option<u32>, log: Option<&str>) -> Option<u32> {
    hit.filter(|_| fp_hit(hit, log).is_none())
}

/// `VEIN VERIFIED <id>` (点数が読めたら ` SCORE=<n> TH=<s1> VIA=FV|FP THS=<s0>,<s1>,<s2>` が続く) /
/// `VEIN NOMATCH`
pub fn verify_line(id: u32, hit: Option<u32>, score: Option<MatchScore>) -> String {
    match hit {
        Some(_) => format!("VEIN VERIFIED {id}{}", score.map(|s| s.suffix()).unwrap_or_default()),
        None => "VEIN NOMATCH".into(),
    }
}

/// `VEIN SYNC INFO USERS=<登録人数> MAX=<上限>`
pub fn sync_info_line(users: u32, max: u32) -> String {
    format!("VEIN SYNC INFO USERS={users} MAX={max}")
}

/// `VEIN IDENTIFIED <id>` (点数が読めたら ` SCORE=<n> TH=<s1> VIA=FV|FP THS=<s0>,<s1>,<s2>` が続く) /
/// `VEIN NOMATCH`
pub fn identify_line(hit: Option<u32>, score: Option<MatchScore>) -> String {
    match hit {
        Some(id) => format!("VEIN IDENTIFIED {id}{}", score.map(|s| s.suffix()).unwrap_or_default()),
        None => "VEIN NOMATCH".into(),
    }
}

/// 同期の書き込み: 外から受けた登録データを足す / 書く。`slot` は組み立て中のもの (スレッドが持つ)。
/// offset 0 は組み立てを最初からやり直す。失敗したら組み立て中のものは捨てる。
/// 戻り値は応答の 1 行: 塊なら `VEIN SYNC WRITE <id> <次の offset>`、END なら
/// `VEIN SYNC WRITTEN <id> <バイト数>` (`STUDY` の有無で行は変わらない)。
/// `STUDY` の塊は覚え込みごとの記録として組み立て、上限・下限だけが変わる ([`TemplateAssembler`])。
/// 途中で `STUDY` の有無が変わったら WRITE_SEQ。**data を行にもログにも出さない**。
/// [`run`] は END の後に動作記録を読み、結果の行の前に [`write_log_line`] を出す ([`sync_write_lines`])
pub fn sync_write(
    slot: &mut Option<TemplateAssembler>,
    port: &mut dyn Port,
    t: &Timeouts,
    cmd: WriteCommand,
) -> Result<String, VeinError> {
    sync_write_to(slot, port, t, cmd, &mut None)
}

/// [`sync_write`] の本体。END でモジュールへの書き込み (WRITE_ENROLL) まで進んだら `wrote` に ID を入れる
fn sync_write_to(
    slot: &mut Option<TemplateAssembler>,
    port: &mut dyn Port,
    t: &Timeouts,
    cmd: WriteCommand,
    wrote: &mut Option<u32>,
) -> Result<String, VeinError> {
    match cmd {
        WriteCommand::Chunk { id, offset, data, study } => {
            let mut asm = match slot.take() {
                Some(a) if offset != 0 && a.id == id && a.study() == study => a,
                _ => TemplateAssembler::new(id, study),
            };
            let next = asm.push(offset, &data)?;
            *slot = Some(asm);
            Ok(format!("VEIN SYNC WRITE {id} {next}"))
        }
        WriteCommand::End { id, study } => {
            let asm = slot.take().filter(|a| a.id == id && a.study() == study).ok_or(VeinError::WriteSeq)?;
            if !asm.buf.starts_with(&TEMPLATE_MAGIC) {
                return Err(VeinError::WriteHeader);
            }
            if asm.buf.len() < asm.min {
                return Err(VeinError::WriteTooSmall);
            }
            connect(port, t)?;
            *wrote = Some(id);
            write_enroll(port, t, id, &asm.buf)?;
            Ok(format!("VEIN SYNC WRITTEN {id} {}", asm.buf.len()))
        }
    }
}

/// [`sync_write`] の応答の行。END でモジュールに書いた回は、成功しても断られても (`READ_FAIL` / `RC=…`)
/// 動作記録を読み、書き込みの塊 ([`write_log_line`]) を結果の行の前に出す。書いていない回 (塊・順序や大きさの
/// 誤り・接続の失敗) と、応答を読み終えた保証の無い回 (無い・時間切れ) は読まない。読めなければ結果の行だけ
fn sync_write_lines(slot: &mut Option<TemplateAssembler>, port: &mut dyn Port, t: &Timeouts, cmd: WriteCommand) -> Vec<String> {
    let mut wrote = None;
    let got = sync_write_to(slot, port, t, cmd, &mut wrote);
    let mut lines = Vec::new();
    if let Some(id) = wrote.filter(|_| !matches!(got, Err(VeinError::NoModule | VeinError::Timeout))) {
        lines.extend(read_match_log(port, t).and_then(|log| write_log_line(id, &log)));
    }
    lines.push(got.unwrap_or_else(err_line));
    lines
}

/// 本番の口を 1 つ処理し、ホストへ出す行を返す (失敗は `ERR VEIN <reason>` の 1 行)。
/// `slot` は [`sync_write`] の組み立て中のもの。**記録を出すのは成功の `VEIN RECORD` 行だけ**
/// (`VEIN ENROLL` / `VEIN IDENTIFY KEEP …` / `VEIN SYNC READ <id> STUDY`) — 失敗の行・ログには出さない
pub fn run(
    cmd: Command,
    slot: &mut Option<TemplateAssembler>,
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
) -> Vec<String> {
    let lines = match cmd {
        Command::Enroll(id, templates) => {
            let got = enroll(port, t, id, templates, on_prompt);
            // 撮れても撮れなくても、その回の撮影の明るさを先に出す (画面が置き方の案内に使う。Refs #352)
            let mut lines = enroll_caplog(port, t, id, &got);
            lines.extend(got.map_or_else(|e| vec![err_line(e)], |rec| record_lines(id, &rec)));
            Ok(lines)
        }
        // 当たったときだけ撮った記録 (`VEIN RECORD 1 …`) を出し、続けて IDENTIFY と同じ結果の行
        // (指紋互換の層だけの当たりは外れと同じ。[`fp_hit`])
        Command::IdentifyKeep | Command::IdentifyKeepAll => capture_identify(port, t, on_prompt).map(|(record, hit, log)| {
            let all = cmd == Command::IdentifyKeepAll;
            // 撮影の明るさの行は当たっても外れても出す (当たった回と比べるため)
            let mut lines: Vec<String> = log.as_deref().and_then(capture_log_line).into_iter().collect();
            if accepted_hit(hit, log.as_deref()).is_some() || all {
                lines.extend(record_lines(SCRATCH_ID, &record));
            }
            lines.extend(match_lines(hit, log.as_deref(), identify_line));
            lines
        }),
        Command::IdentifyKeepLate => {
            let mut lines = Vec::new();
            identify_keep_late(port, t, on_prompt, &mut |l| lines.push(l));
            Ok(lines)
        }
        Command::Identify => identify(port, t, on_prompt).map(|hit| {
            let log = read_match_log(port, t);
            let mut lines = verify_caplog(log.as_deref());
            lines.extend(match_lines(hit, log.as_deref(), identify_line));
            lines
        }),
        Command::Verify(id) => verify_id(port, t, id, on_prompt).map(|hit| {
            let log = read_match_log(port, t);
            let caplog = verify_caplog(log.as_deref());
            // モジュールの VERIFY <id> は指定外の ID に当たっても成功を返す (同じ指を 98・99 に入れて
            // VERIFY 99 → 98、2026-11-06 実機。引数を仕様の 10 バイトにしても同じ)。指定と違えば不一致
            let other = hit.filter(|&h| h != id);
            let mut lines = match_lines(hit.filter(|&h| h == id), log.as_deref(), |hit, score| verify_line(id, hit, score));
            if let (Some(o), Some(last)) = (other, lines.last_mut()) {
                last.push_str(&format!(" OTHER={o}"));
            }
            caplog.into_iter().chain(lines).collect()
        }),
        Command::SyncWrite(w) => Ok(sync_write_lines(slot, port, t, w)),
        Command::SyncClear(id) => clear(port, t, id).map(|()| vec![format!("VEIN SYNC CLEARED {id}")]),
        Command::SyncInfo => test_capacity(port, t).map(|(users, max)| vec![sync_info_line(users, max)]),
        Command::SyncReadStudy(id) => sync_read_study(port, t, id),
        Command::Security(level) => match level {
            None => read_security(port, t),
            Some(level) => write_security(port, t, level),
        }
        .map(|level| vec![security_line(level)]),
        // vein スレッドが先に受けて状態を替える。ここへ来るのは応答の行を組むときだけ
        Command::Auto(secs) => Ok(vec![auto_ok_line(secs)]),
    };
    lines.unwrap_or_else(|e| vec![err_line(e)])
}

/// [`run`] と同じだが、行を出せた順に `emit` へ渡す。`VEIN IDENTIFY KEEP LATE` は結果の行を後ろの撮影より先に
/// 出す ([`identify_keep_late`])。ほかの口は [`run`] の行をまとめて渡す
pub fn run_each(
    cmd: Command,
    slot: &mut Option<TemplateAssembler>,
    port: &mut dyn Port,
    t: &Timeouts,
    on_prompt: &mut dyn FnMut(Prompt),
    emit: &mut dyn FnMut(String),
) {
    if cmd == Command::IdentifyKeepLate {
        identify_keep_late(port, t, on_prompt, emit);
        return;
    }
    for line in run(cmd, slot, port, t, on_prompt) {
        emit(line);
    }
}

/// `VEIN TEST VERIFY <id> RC=<1 バイト目> DATA=<残り>` (大文字 16 進)。
/// DATA は先頭 [`VERIFY_DATA_MAX`] バイトまでで切る
pub fn test_verify_line(id: u32, data: &[u8]) -> String {
    use core::fmt::Write;
    let rc = data.first().copied().unwrap_or(0);
    let rest = data.get(1..).unwrap_or(&[]);
    let mut s = format!("VEIN TEST VERIFY {id} RC={rc:02X} DATA=");
    for b in rest.iter().take(VERIFY_DATA_MAX) {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// 指の状態の問い合わせの結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FingerReply {
    /// 指が置かれている
    Present,
    /// 置かれていない
    Absent,
    /// コマンド非対応 (`01 10`)。**これだけが「この機種では見張れない」の根拠**
    Unsupported,
    /// 失敗 (時間切れ・壊れた応答・他の失敗コード・データの形が想定外)。一時的とみなす
    Failed(VeinError),
}

/// 指の状態を 1 回問い合わせる ([`CMD_FINGER_STATE`]、接続済みであること)。
///
/// 応答の読み方は**推測**: 成功 (`bData[0]` = 0) のとき `bData[1]` が 1 なら有る、0 なら無い。
/// それ以外の値は想定外として [`FingerReply::Failed`] (`ReadFail`)。実機で確かめるまで
/// 見張りは「想定外」を一時的な失敗として扱い、止まらない
pub fn finger_state(port: &mut dyn Port, t: &Timeouts) -> FingerReply {
    let p = match exchange(port, t, CMD_FINGER_STATE, &[]) {
        Ok(p) => p,
        Err(e) => return FingerReply::Failed(e),
    };
    match (p.data[0], p.data[1]) {
        (XG_ERR_SUCCESS, 0) => FingerReply::Absent,
        (XG_ERR_SUCCESS, 1) => FingerReply::Present,
        (XG_ERR_SUCCESS, _) => FingerReply::Failed(VeinError::ReadFail),
        (XG_ERR_FAIL, XG_ERR_NO_SUPPORT) => FingerReply::Unsupported,
        (XG_ERR_FAIL, code) => FingerReply::Failed(VeinError::Rc(code)),
        _ => FingerReply::Failed(VeinError::ReadFail),
    }
}

/// 見張りの問い合わせ間隔 (ミリ秒)。連続で失敗している間は延ばす
pub const WATCH_INTERVAL_MS: u32 = 100;
/// 連続で失敗しているときの間隔
pub const WATCH_BACKOFF_MS: u32 = 5_000;
/// この回数だけ続けて失敗したら間隔を延ばす
pub const WATCH_BACKOFF_AFTER: u32 = 3;

/// 見張り 1 回の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchPoll {
    /// 何も出さない
    Idle,
    /// 指が「無い → 有る」に変わった (`EVT VEIN FINGER`)
    Finger,
    /// 非対応 (`01 10`)。見張りをやめる (`EVT VEIN FINGER UNSUPPORTED`)
    Unsupported,
}

/// 指の見張りの状態。vein スレッドが依頼の無い回に [`FingerWatch::poll`] を呼ぶ
#[derive(Debug, Clone, Default)]
pub struct FingerWatch {
    connected: bool,
    /// 「無い」を見た後か。false の間は「有る」を見ても出さない
    /// (起動時から置かれている指・読み取り直後の同じ指で 2 回目が走らないように)
    armed: bool,
    fails: u32,
}

impl FingerWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// 次の問い合わせまでの間隔
    pub fn interval_ms(&self) -> u32 {
        if self.fails >= WATCH_BACKOFF_AFTER {
            WATCH_BACKOFF_MS
        } else {
            WATCH_INTERVAL_MS
        }
    }

    /// 連続で失敗している (間隔が延びている) か。ログを状態の変わり目だけにするため
    pub fn is_failing(&self) -> bool {
        self.fails >= WATCH_BACKOFF_AFTER
    }

    /// 読み取り (VEIN CAPTURE) の後。接続し直し、いったん「無い」を見るまで出さない
    pub fn after_capture(&mut self) {
        self.connected = false;
        self.armed = false;
    }

    /// 1 回問い合わせる。接続していなければ先に接続する
    pub fn poll(&mut self, port: &mut dyn Port, t: &Timeouts) -> WatchPoll {
        if !self.connected {
            if connect(port, t).is_err() {
                self.fails = self.fails.saturating_add(1);
                return WatchPoll::Idle;
            }
            self.connected = true;
        }
        match finger_state(port, t) {
            FingerReply::Absent => {
                self.fails = 0;
                self.armed = true;
                WatchPoll::Idle
            }
            FingerReply::Present => {
                self.fails = 0;
                if self.armed {
                    self.armed = false;
                    WatchPoll::Finger
                } else {
                    WatchPoll::Idle
                }
            }
            FingerReply::Unsupported => WatchPoll::Unsupported,
            FingerReply::Failed(_) => {
                // 一時的な失敗。次は接続し直してから
                self.fails = self.fails.saturating_add(1);
                self.connected = false;
                WatchPoll::Idle
            }
        }
    }
}

/// `VEIN AUTO ON <秒>` の秒数の範囲
pub const AUTO_SECS_MAX: u16 = 300;

/// `VEIN AUTO` の状態 (Refs ippoan/alc-app#813)。有効の間に見張りが「無い → 有る」を見たら、画面との往復を
/// 挟まずにファームが素の `VEIN IDENTIFY` を走らせる。OFF に戻るのは期限切れ・ほかの `VEIN …` 命令
/// ([`AutoIdentify::on_other_command`])・再起動 (スレッドの局所変数なので消える)。
/// 時刻はスレッドの起動からのミリ秒 (単調)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutoIdentify {
    /// 有効の期限 (この時刻を過ぎたら OFF)。`None` は OFF
    until_ms: Option<u64>,
}

impl AutoIdentify {
    /// `VEIN AUTO ON <秒>` (`Some`) / `VEIN AUTO OFF` (`None`) を受けた
    pub fn set(&mut self, secs: Option<u16>, now_ms: u64) {
        self.until_ms = secs.map(|s| now_ms + u64::from(s) * 1000);
    }

    /// ほかの `VEIN …` 命令を受けた (画面が自分で操作を始めた) ので OFF にする
    pub fn on_other_command(&mut self) {
        self.until_ms = None;
    }

    /// 見張りが `EVT VEIN FINGER` を出した直後に呼ぶ。有効なら走らせる照合 (素の IDENTIFY) を返す。
    /// 期限を過ぎていたら OFF にして `None`
    pub fn on_finger(&mut self, now_ms: u64) -> Option<Command> {
        match self.until_ms {
            Some(until) if now_ms < until => Some(Command::Identify),
            _ => {
                self.until_ms = None;
                None
            }
        }
    }
}

/// `VEIN AUTO` の応答行: `OK VEIN AUTO ON <秒>` / `OK VEIN AUTO OFF`
pub fn auto_ok_line(secs: Option<u16>) -> String {
    match secs {
        Some(s) => format!("OK VEIN AUTO ON {s}"),
        None => "OK VEIN AUTO OFF".into(),
    }
}

/// 自動の照合の結果の行: 素の IDENTIFY の行の先頭 `VEIN ` を `EVT VEIN AUTO ` に、`ERR VEIN ` を
/// `EVT VEIN AUTO ERR ` に置き換える。画面の arbiter は応答を行の中から探すので、書き換えた行に
/// `VEIN IDENTIFIED ` / `VEIN NOMATCH` / `VEIN MATCHLOG` を残さない (直後の画面の要求の応答と取り違えるため)
pub fn auto_line(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("ERR VEIN ") {
        format!("EVT VEIN AUTO ERR {rest}")
    } else {
        format!("EVT VEIN AUTO {}", line.strip_prefix("VEIN ").unwrap_or(line))
    }
}

/// `VEIN FINGER?` の応答行 (改行なし): `VEIN FINGER 0` / `VEIN FINGER 1` /
/// `ERR VEIN UNSUPPORTED` / `ERR VEIN <reason>`
pub fn finger_line(r: FingerReply) -> String {
    match r {
        FingerReply::Present => "VEIN FINGER 1".into(),
        FingerReply::Absent => "VEIN FINGER 0".into(),
        FingerReply::Unsupported => "ERR VEIN UNSUPPORTED".into(),
        FingerReply::Failed(e) => err_line(e),
    }
}

/// 登録データ ([`capture`] の結果。1:N 用のテンプレート、先頭 `DE ED DE ED`) から、
/// ホストへ送る 0xBDBD の特徴量 ([`CHARA_LEN`] バイト) を取り出す。
///
/// 取り出しは vein-match-search の `template_to_charas` (外側ヘッダ → AES の包み → 記録の
/// 各件の先頭 0x448 バイト)。読み取り 1 回 = 撮像 1 回 ([`ENROLL_TEMPLATES`]) なので
/// **件数はちょうど 1**。0 件・2 件以上・形式違い・版違い・未対応の層 (LZW) はどれも
/// 応答の破損として [`VeinError::ReadFail`] にする (ホストの `ERR VEIN` の解釈は変えない)
pub fn extract_chara(enroll: &[u8]) -> Result<[u8; CHARA_LEN], VeinError> {
    match vein_match_search::template_to_charas(enroll).as_deref() {
        Ok([chara]) => Ok(*chara),
        _ => Err(VeinError::ReadFail),
    }
}

/// 成功の行 `VEIN CHARA <大文字 16 進>` (改行なし)
pub fn chara_line(chara: &[u8]) -> String {
    use core::fmt::Write;
    let mut s = String::with_capacity(11 + chara.len() * 2);
    s.push_str("VEIN CHARA ");
    for b in chara {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// 失敗の行 `ERR VEIN <reason>` (改行なし)
pub fn err_line(e: VeinError) -> String {
    format!("ERR VEIN {}", e.reason())
}

/// `vein` feature を持たないビルドの応答
pub const UNSUPPORTED_LINE: &str = "ERR VEIN: unsupported";

/// `VEIN SAY <x>` の案内音声
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VeinVoice {
    /// 「指を置いてください」
    Place,
    /// 「もう一度置いてください」
    Again,
    /// 「登録完了しました」(既存の音声)
    Enrolled,
    /// 「読み取れませんでした」
    Failed,
}

impl VeinVoice {
    /// 行の語 (大文字小文字は問わない)
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "PLACE" => Some(Self::Place),
            "AGAIN" => Some(Self::Again),
            "ENROLLED" => Some(Self::Enrolled),
            "FAILED" => Some(Self::Failed),
            _ => None,
        }
    }

    /// `OK VEIN SAY <label>` の label
    pub fn label(self) -> &'static str {
        match self {
            Self::Place => "PLACE",
            Self::Again => "AGAIN",
            Self::Enrolled => "ENROLLED",
            Self::Failed => "FAILED",
        }
    }
}

/// 案内音声を受け付けたときの行 `OK VEIN SAY <label>`
pub fn say_ok_line(v: VeinVoice) -> String {
    format!("OK VEIN SAY {}", v.label())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    /// 仕様書 §1.2.2 の例 (接続): 送信
    const SPEC_CONNECT_SEND: [u8; 24] = [
        0xBB, 0xAA, 0x00, 0x01, 0x00, 0x08, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xEE, 0x02,
    ];
    /// 同 受信 (データ部の末尾が 0x02、和 0x039D)
    const SPEC_CONNECT_RECV: [u8; 24] = [
        0xBB, 0xAA, 0x00, 0x01, 0x00, 0x10, 0x00, 0x37, 0x2D, 0x31, 0xB0, 0xE0, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x9D, 0x03,
    ];

    /// 台本どおりに応答する偽の UART。`script` は「送信 1 回ごとに返す応答」の列
    /// (None = 何も返さない)。`noise` は最初の recv の前に混ぜるバイト
    struct FakePort {
        sent: Vec<Vec<u8>>,
        script: VecDeque<Option<Vec<u8>>>,
        rx: VecDeque<u8>,
        /// recv 1 回で渡す上限 (分割到着を再現する)
        max_per_recv: usize,
        send_ok: bool,
        discards: usize,
        pauses: Vec<u32>,
        /// [`Port::set_baud`] で切り替えた速度の並び
        bauds: Vec<u32>,
        /// 送信の回数。port を借りている間 (途中経過の受け取り中) にも外から読めるよう共有する
        sends: Rc<Cell<usize>>,
        /// 送信がこの回数に達したら `VEIN CANCEL` が立っている ([`Port::canceled`])。`None` は立たない
        cancel_at: Option<usize>,
    }

    impl FakePort {
        fn new(script: Vec<Option<Vec<u8>>>) -> Self {
            Self {
                sent: Vec::new(),
                script: script.into(),
                rx: VecDeque::new(),
                max_per_recv: 7,
                send_ok: true,
                discards: 0,
                pauses: Vec::new(),
                bauds: Vec::new(),
                sends: Rc::default(),
                cancel_at: None,
            }
        }

        /// 送信が `n` 回に達したら取り消しが立つ port
        fn canceling_at(script: Vec<Option<Vec<u8>>>, n: usize) -> Self {
            Self { cancel_at: Some(n), ..Self::new(script) }
        }
    }

    impl Port for FakePort {
        fn send(&mut self, bytes: &[u8]) -> bool {
            self.sent.push(bytes.to_vec());
            self.sends.set(self.sent.len());
            if !self.send_ok {
                return false;
            }
            if let Some(Some(reply)) = self.script.pop_front() {
                self.rx.extend(reply);
            }
            true
        }
        fn discard_input(&mut self) {
            self.discards += 1;
            self.rx.clear();
        }
        fn recv(&mut self, buf: &mut [u8], _timeout_ms: u32) -> usize {
            let n = buf.len().min(self.rx.len()).min(self.max_per_recv);
            for b in buf.iter_mut().take(n) {
                *b = self.rx.pop_front().unwrap();
            }
            n
        }
        fn pause(&mut self, ms: u32) {
            self.pauses.push(ms);
        }
        fn set_baud(&mut self, bps: u32) {
            self.bauds.push(bps);
        }
        fn canceled(&self) -> bool {
            self.cancel_at.is_some_and(|n| self.sent.len() >= n)
        }
    }

    fn reply(cmd: u8, data: &[u8]) -> Vec<u8> {
        let mut p = command(cmd, data);
        // 応答の bDataLen はモジュールが決める。和は組み直す
        p[5] = 0x10;
        let sum = checksum(&p[..22]);
        p[22..].copy_from_slice(&sum.to_le_bytes());
        p.to_vec()
    }

    fn chunk(data: &[u8]) -> Vec<u8> {
        let mut v = data.to_vec();
        v.extend_from_slice(&checksum(data).to_le_bytes());
        v
    }

    fn connected() -> Option<Vec<u8>> {
        Some(SPEC_CONNECT_RECV.to_vec())
    }

    /// 削除の応答 (未登録の ID なら失敗が返るが、capture は気にしない)
    fn cleared() -> Option<Vec<u8>> {
        Some(reply(CMD_CLEAR_ENROLL, &[XG_ERR_FAIL, 0x07]))
    }

    /// 登録の応答: 置いて → 離して → 完了 (ENROLL 1 回の送信に続けて届く)
    fn enrolled() -> Option<Vec<u8>> {
        let mut v = reply(CMD_ENROLL, &[XG_INPUT_FINGER]);
        v.extend(reply(CMD_ENROLL, &[XG_RELEASE_FINGER]));
        v.extend(reply(CMD_ENROLL, &[XG_ERR_SUCCESS, 1]));
        Some(v)
    }

    /// 本番の登録 ([`ENROLL_TEMPLATES_PRODUCTION`] 本) の応答。2 枚目で 1 回撮り直しが入る
    fn enrolled_production() -> Option<Vec<u8>> {
        enrolled_n(ENROLL_TEMPLATES_PRODUCTION)
    }

    /// 本数 `n` の登録の応答 (撮り直し無し。1 枚ごとに 置いて → 離して)
    fn enrolled_n(n: u8) -> Option<Vec<u8>> {
        let mut v = Vec::new();
        for k in 0..n {
            v.extend(reply(CMD_ENROLL, &[XG_INPUT_FINGER, k]));
            v.extend(reply(CMD_ENROLL, &[XG_RELEASE_FINGER, k]));
        }
        v.extend(reply(CMD_ENROLL, &[XG_ERR_SUCCESS, n]));
        Some(v)
    }

    fn size(n: usize) -> Option<Vec<u8>> {
        Some(reply(CMD_READ_ENROLL, &[0x00, n as u8, (n >> 8) as u8]))
    }

    /// 接続 → 削除 → 登録 → 大きさ `n` までの台本
    fn head(n: usize) -> Vec<Option<Vec<u8>>> {
        vec![connected(), cleared(), enrolled(), size(n)]
    }

    fn run(port: &mut dyn Port) -> Result<Vec<u8>, VeinError> {
        capture(port, &Timeouts::DEFAULT, &mut |_| {})
    }

    /// `n` 回目 (1 始まり) の送信だけ失敗する UART
    struct FailAt(FakePort, usize);
    impl Port for FailAt {
        fn send(&mut self, b: &[u8]) -> bool {
            self.0.send(b) && self.0.sent.len() != self.1
        }
        fn discard_input(&mut self) {
            self.0.discard_input()
        }
        fn recv(&mut self, buf: &mut [u8], t: u32) -> usize {
            self.0.recv(buf, t)
        }
        fn pause(&mut self, ms: u32) {
            self.0.pause(ms)
        }
    }

    /// 実機の登録データの形 (先頭 `DE ED DE ED`) を真似た見本。中身は解釈しないので形だけ
    fn sample_chara(n: usize) -> Vec<u8> {
        let mut v: Vec<u8> = (0..n).map(|i| (i * 7 + 3) as u8).collect();
        v[..4].copy_from_slice(&[0xDE, 0xED, 0xDE, 0xED]);
        v
    }

    fn finger(present: Option<u8>) -> Option<Vec<u8>> {
        present.map(|v| reply(CMD_FINGER_STATE, &[XG_ERR_SUCCESS, v]))
    }

    fn fp(script: Vec<Option<Vec<u8>>>) -> FingerReply {
        finger_state(&mut FakePort::new(script), &Timeouts::DEFAULT)
    }

    #[test]
    fn finger_state_kinds() {
        assert_eq!(fp(vec![finger(Some(1))]), FingerReply::Present);
        assert_eq!(fp(vec![finger(Some(0))]), FingerReply::Absent);
        // コマンド非対応 (01 10) だけが Unsupported
        assert_eq!(
            fp(vec![Some(reply(CMD_FINGER_STATE, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]))]),
            FingerReply::Unsupported
        );
        // 他の失敗コード・時間切れ・壊れた応答・想定外のデータ・別コマンドの応答は一時的な失敗
        assert_eq!(
            fp(vec![Some(reply(CMD_FINGER_STATE, &[XG_ERR_FAIL, 0x07]))]),
            FingerReply::Failed(VeinError::Rc(0x07))
        );
        assert_eq!(fp(vec![None]), FingerReply::Failed(VeinError::Timeout));
        assert_eq!(
            fp(vec![Some(SPEC_CONNECT_RECV[..5].to_vec())]),
            FingerReply::Failed(VeinError::ReadFail)
        );
        assert_eq!(fp(vec![finger(Some(7))]), FingerReply::Failed(VeinError::ReadFail));
        assert_eq!(
            fp(vec![Some(reply(CMD_FINGER_STATE, &[0x42]))]),
            FingerReply::Failed(VeinError::ReadFail)
        );
        assert_eq!(
            fp(vec![Some(reply(CMD_CONNECTION, &[0, 1]))]),
            FingerReply::Failed(VeinError::ReadFail)
        );
        let mut port = FakePort::new(vec![]);
        port.send_ok = false;
        assert_eq!(
            finger_state(&mut port, &Timeouts::DEFAULT),
            FingerReply::Failed(VeinError::ReadFail)
        );
    }

    #[test]
    fn finger_state_sends_command_without_data() {
        let mut port = FakePort::new(vec![finger(Some(0))]);
        finger_state(&mut port, &Timeouts::DEFAULT);
        assert_eq!(port.sent, vec![command(CMD_FINGER_STATE, &[]).to_vec()]);
    }

    #[test]
    fn finger_lines() {
        assert_eq!(finger_line(FingerReply::Present), "VEIN FINGER 1");
        assert_eq!(finger_line(FingerReply::Absent), "VEIN FINGER 0");
        assert_eq!(finger_line(FingerReply::Unsupported), "ERR VEIN UNSUPPORTED");
        assert_eq!(
            finger_line(FingerReply::Failed(VeinError::Rc(0x07))),
            "ERR VEIN RC=07"
        );
    }

    #[test]
    fn connect_sends_spec_packet() {
        let mut port = FakePort::new(vec![connected()]);
        assert_eq!(connect(&mut port, &Timeouts::DEFAULT), Ok(()));
        assert_eq!(port.sent[0], SPEC_CONNECT_SEND.to_vec());
    }

    /// 見張りを台本で進める: 接続 1 回 + 問い合わせ n 回
    fn watch_run(script: Vec<Option<Vec<u8>>>, polls: usize) -> (Vec<WatchPoll>, FakePort) {
        let mut port = FakePort::new(script);
        let mut w = FingerWatch::new();
        let out = (0..polls).map(|_| w.poll(&mut port, &Timeouts::DEFAULT)).collect();
        (out, port)
    }

    #[test]
    fn watch_emits_only_on_absent_to_present() {
        // 起動時から指がある → 出さない / 離れた → 置いた で 1 回 / 置いたままなら出さない
        let (out, port) = watch_run(
            vec![
                connected(),
                finger(Some(1)),
                finger(Some(0)),
                finger(Some(1)),
                finger(Some(1)),
                finger(Some(0)),
                finger(Some(1)),
            ],
            6,
        );
        use WatchPoll::*;
        assert_eq!(out, vec![Idle, Idle, Finger, Idle, Idle, Finger]);
        // 接続は最初の 1 回だけ (問い合わせのたびには送らない)
        assert_eq!(port.sent.iter().filter(|p| p[3] == CMD_CONNECTION).count(), 1);
    }

    #[test]
    fn watch_after_capture_needs_absent_and_reconnects() {
        let mut port = FakePort::new(vec![
            connected(),
            finger(Some(0)),
            finger(Some(1)),
            connected(),
            finger(Some(1)),
            finger(Some(0)),
            finger(Some(1)),
        ]);
        let t = Timeouts::DEFAULT;
        let mut w = FingerWatch::new();
        assert_eq!(w.poll(&mut port, &t), WatchPoll::Idle);
        assert_eq!(w.poll(&mut port, &t), WatchPoll::Finger);
        w.after_capture();
        // 撮った直後の同じ指では出さない (接続し直してから問い合わせる)
        assert_eq!(w.poll(&mut port, &t), WatchPoll::Idle);
        assert_eq!(w.poll(&mut port, &t), WatchPoll::Idle);
        assert_eq!(w.poll(&mut port, &t), WatchPoll::Finger);
        assert_eq!(port.sent.iter().filter(|p| p[3] == CMD_CONNECTION).count(), 2);
    }

    #[test]
    fn watch_unsupported_only_on_01_10() {
        let (out, _) = watch_run(
            vec![
                connected(),
                Some(reply(CMD_FINGER_STATE, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT])),
            ],
            1,
        );
        assert_eq!(out, vec![WatchPoll::Unsupported]);
    }

    #[test]
    fn watch_transient_failures_back_off_then_recover() {
        let mut port = FakePort::new(vec![
            None, // 接続に応答なし
            None,
            None,
            connected(),
            finger(Some(0)),
        ]);
        let t = Timeouts::DEFAULT;
        let mut w = FingerWatch::new();
        assert_eq!(w.interval_ms(), WATCH_INTERVAL_MS);
        for _ in 0..WATCH_BACKOFF_AFTER {
            assert_eq!(w.poll(&mut port, &t), WatchPoll::Idle);
        }
        assert!(w.is_failing());
        assert_eq!(w.interval_ms(), WATCH_BACKOFF_MS);
        // 戻ったら成功で間隔も戻る
        assert_eq!(w.poll(&mut port, &t), WatchPoll::Idle);
        assert!(!w.is_failing());
        assert_eq!(w.interval_ms(), WATCH_INTERVAL_MS);
    }

    #[test]
    fn watch_failed_reply_reconnects_and_keeps_watching() {
        // 時間切れ・壊れた応答・想定外のデータは止めずに接続し直す
        let (out, port) = watch_run(
            vec![
                connected(),
                None,
                connected(),
                finger(Some(9)),
                connected(),
                finger(Some(0)),
                finger(Some(1)),
            ],
            4,
        );
        use WatchPoll::*;
        assert_eq!(out, vec![Idle, Idle, Idle, Finger]);
        assert_eq!(port.sent.iter().filter(|p| p[3] == CMD_CONNECTION).count(), 3);
    }

    #[test]
    fn command_matches_spec_example() {
        assert_eq!(command(CMD_CONNECTION, DEFAULT_PASSWORD), SPEC_CONNECT_SEND);
    }

    #[test]
    fn command_truncates_data_over_16() {
        let p = command(0x55, &[1u8; 20]);
        assert_eq!(p[5], 16);
        assert_eq!(&p[6..22], &[1u8; 16]);
        assert_eq!(parse_packet(&p).unwrap().cmd, 0x55);
    }

    #[test]
    fn checksum_wraps_at_16_bits() {
        assert_eq!(checksum(&[0xFF; 300]), (0xFFu32 * 300 % 0x10000) as u16);
        assert_eq!(checksum(&[]), 0);
    }

    #[test]
    fn parse_packet_accepts_spec_reply() {
        let p = parse_packet(&SPEC_CONNECT_RECV).unwrap();
        assert_eq!(p.cmd, CMD_CONNECTION);
        assert_eq!(p.data[0], XG_ERR_SUCCESS);
        assert_eq!(p.data[15], 0x02);
    }

    #[test]
    fn parse_packet_rejects_bad_prefix_and_checksum() {
        let mut bad = SPEC_CONNECT_RECV;
        bad[0] = 0xAA;
        assert_eq!(parse_packet(&bad), Err(PacketError::Prefix));
        let mut bad = SPEC_CONNECT_RECV;
        bad[10] ^= 1;
        assert_eq!(parse_packet(&bad), Err(PacketError::Checksum));
    }

    #[test]
    fn read_data_request_layout() {
        let p = read_data_request(CMD_READ_DATA, CMD_READ_ENROLL, 0x200, 0x48);
        assert_eq!(p[3], CMD_READ_DATA);
        assert_eq!(p[5], 9);
        assert_eq!(&p[6..15], &[0x22, 0x00, 0x02, 0, 0, 0x48, 0x00, 0, 0]);
        assert!(parse_packet(&p).is_ok());
        // WRITE_DATA は同じ並びで、種別が WRITE_ENROLL (0x23)
        let p = read_data_request(CMD_WRITE_DATA, CMD_WRITE_ENROLL, 0x200, 0x48);
        assert_eq!(p[3], CMD_WRITE_DATA);
        assert_eq!(&p[6..15], &[0x23, 0x00, 0x02, 0, 0, 0x48, 0x00, 0, 0]);
    }

    #[test]
    fn verify_chunk_checks_sum_and_length() {
        let c = chunk(&[1, 2, 3]);
        assert_eq!(verify_chunk(&c, 3), Some(&[1u8, 2, 3][..]));
        assert_eq!(verify_chunk(&c[..4], 3), None);
        let mut bad = c.clone();
        bad[4] ^= 1;
        assert_eq!(verify_chunk(&bad, 3), None);
    }

    #[test]
    fn chunks_split_by_512() {
        let v: Vec<_> = chunks(0x448).collect();
        assert_eq!(v, vec![(0, 512), (512, 512), (1024, 72)]);
        assert_eq!(chunks(512).collect::<Vec<_>>(), vec![(0, 512)]);
        assert_eq!(chunks(0).count(), 0);
        // 実機の大きさ (0x1FDC) は 16 塊、最後は 476 バイト
        let real: Vec<_> = chunks(0x1FDC).collect();
        assert_eq!(real.len(), 16);
        assert_eq!(real[15], (15 * 512, 0x1FDC - 15 * 512));
    }

    #[test]
    fn enroll_reply_kinds() {
        let pk = |d: &[u8]| parse_packet(&reply(CMD_ENROLL, d).try_into().unwrap()).unwrap();
        assert_eq!(enroll_reply(&pk(&[0x00, 1, 2])), EnrollReply::Done);
        assert_eq!(
            enroll_reply(&pk(&[XG_INPUT_FINGER])),
            EnrollReply::Prompt(Prompt::Place)
        );
        assert_eq!(
            enroll_reply(&pk(&[XG_RELEASE_FINGER])),
            EnrollReply::Prompt(Prompt::Release)
        );
        assert_eq!(
            enroll_reply(&pk(&[XG_ERR_FAIL, 0x0B])),
            EnrollReply::Failed(0x0B)
        );
        assert_eq!(enroll_reply(&pk(&[0x42])), EnrollReply::Unknown(0x42));
        // 撮れなかった / 違う指は終わりではなく撮り直し (§2.2.20)
        assert_eq!(
            enroll_reply(&pk(&[XG_ERR_FAIL, XG_ERR_NO_VEIN])),
            EnrollReply::Prompt(Prompt::Retry(XG_ERR_NO_VEIN))
        );
        assert_eq!(
            enroll_reply(&pk(&[XG_ERR_FAIL, XG_ERR_NO_SAME_FINGER])),
            EnrollReply::Prompt(Prompt::Retry(XG_ERR_NO_SAME_FINGER))
        );
    }

    #[test]
    fn reasons_and_lines() {
        assert_eq!(err_line(VeinError::NoModule), "ERR VEIN NO_MODULE");
        assert_eq!(err_line(VeinError::Timeout), "ERR VEIN TIMEOUT");
        assert_eq!(err_line(VeinError::NoFinger), "ERR VEIN NO_FINGER");
        assert_eq!(err_line(VeinError::ReadFail), "ERR VEIN READ_FAIL");
        assert_eq!(err_line(VeinError::Rc(0x0C)), "ERR VEIN RC=0C");
        assert_eq!(chara_line(&[0x0A, 0xBD]), "VEIN CHARA 0ABD");
        assert_eq!(chara_line(&sample_chara(0x1FDC)).len(), 11 + 2 * 0x1FDC);
    }

    #[test]
    fn voice_parse_and_label() {
        for v in [
            VeinVoice::Place,
            VeinVoice::Again,
            VeinVoice::Enrolled,
            VeinVoice::Failed,
        ] {
            assert_eq!(VeinVoice::parse(v.label()), Some(v));
            assert_eq!(VeinVoice::parse(&v.label().to_ascii_lowercase()), Some(v));
        }
        assert_eq!(VeinVoice::parse("HELLO"), None);
        assert_eq!(say_ok_line(VeinVoice::Enrolled), "OK VEIN SAY ENROLLED");
    }

    #[test]
    fn capture_happy_path() {
        let chara = sample_chara(0x448);
        let mut script = head(chara.len());
        for (off, len) in chunks(chara.len()) {
            script.push(Some(chunk(&chara[off..off + len])));
        }
        script.push(cleared());
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let got = capture(&mut port, &Timeouts::DEFAULT, &mut |p| prompts.push(p));
        assert_eq!(got, Ok(chara));
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Release]);
        // 接続 → 削除 → 登録 → 大きさ → READ_DATA ×3 → 削除
        assert_eq!(port.sent.len(), 8);
        assert_eq!(port.sent[0], SPEC_CONNECT_SEND.to_vec());
        assert_eq!(&port.sent[1][3..10], &[CMD_CLEAR_ENROLL, 0, 4, 1, 0, 0, 0]);
        // 登録: ID 1、テンプレート 1、撮り直し 2 (仕様書の例と同じ 12 バイト)
        assert_eq!(
            &port.sent[2][3..18],
            &[CMD_ENROLL, 0, 12, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0]
        );
        assert_eq!(&port.sent[3][3..10], &[CMD_READ_ENROLL, 0, 4, 1, 0, 0, 0]);
        assert_eq!(
            &port.sent[6][6..15],
            &[0x22, 0x00, 0x04, 0, 0, 0x48, 0, 0, 0]
        );
        assert_eq!(port.sent[7][3], CMD_CLEAR_ENROLL);
    }

    #[test]
    fn capture_ok_even_if_final_clear_is_silent() {
        let data = vec![0xDE, 0xED, 1, 2];
        let mut script = head(4);
        script.push(Some(chunk(&data)));
        script.push(None);
        let mut port = FakePort::new(script);
        assert_eq!(run(&mut port), Ok(data));
    }

    #[test]
    fn capture_skips_garbage_before_prefix() {
        let data = vec![0xDE, 0xED, 1, 2];
        let mut noisy = vec![0x00, 0xBB, 0x13];
        noisy.extend(SPEC_CONNECT_RECV);
        let mut script = head(4);
        script[0] = Some(noisy);
        script.push(Some(chunk(&data)));
        let mut port = FakePort::new(script);
        assert_eq!(run(&mut port), Ok(data));
    }

    #[test]
    fn capture_retries_bad_chunk() {
        let data = vec![9u8; 10];
        let mut bad = chunk(&data);
        bad[0] ^= 0xFF;
        let mut script = head(10);
        script.extend([Some(bad), None, Some(chunk(&data)), cleared()]);
        let mut port = FakePort::new(script);
        assert_eq!(run(&mut port), Ok(data));
        // 送る前に毎回残りを捨てる (接続・削除・登録・大きさ・塊 3 回・削除)
        assert_eq!(port.discards, 8);
    }

    #[test]
    fn capture_gives_up_after_retries() {
        let mut script = head(10);
        script.extend([None, None, None]);
        let mut port = FakePort::new(script);
        assert_eq!(run(&mut port), Err(VeinError::ReadFail));
        assert_eq!(port.sent.len(), 4 + READ_RETRIES);
    }

    #[test]
    fn capture_chunk_cut_short_is_retried_then_fails() {
        let short = chunk(&[1u8; 10])[..5].to_vec();
        let mut script = head(10);
        script.extend([Some(short.clone()), Some(short.clone()), Some(short)]);
        let mut port = FakePort::new(script);
        assert_eq!(run(&mut port), Err(VeinError::ReadFail));
    }

    #[test]
    fn capture_read_data_send_fails_is_retried() {
        let data = vec![5u8; 3];
        let mut script = head(3);
        script.extend([None, Some(chunk(&data)), cleared()]);
        let mut port = FailAt(FakePort::new(script), 5);
        assert_eq!(run(&mut port), Ok(data));
    }

    #[test]
    fn capture_no_module_when_silent() {
        let mut port = FakePort::new(vec![None]);
        assert_eq!(run(&mut port), Err(VeinError::NoModule));
    }

    #[test]
    fn capture_no_module_when_send_fails() {
        let mut port = FakePort::new(vec![]);
        port.send_ok = false;
        assert_eq!(run(&mut port), Err(VeinError::NoModule));
    }

    #[test]
    fn capture_connect_errors() {
        let one = |r: Vec<u8>| run(&mut FakePort::new(vec![Some(r)]));
        // 途中で途絶えた接続応答
        assert_eq!(one(SPEC_CONNECT_RECV[..10].to_vec()), Err(VeinError::ReadFail));
        // 別コマンドの応答
        assert_eq!(one(reply(0x02, &[0])), Err(VeinError::ReadFail));
        // パスワード違い (XG_ERR_INVALID_PWD = 0x04)
        assert_eq!(
            one(reply(CMD_CONNECTION, &[XG_ERR_FAIL, 0x04])),
            Err(VeinError::Rc(0x04))
        );
        // 和が合わない
        let mut bad = SPEC_CONNECT_RECV.to_vec();
        bad[8] ^= 1;
        assert_eq!(one(bad), Err(VeinError::ReadFail));
        // 1 バイトだけ届いて途絶えた (識別子の 2 バイト目が来ない)
        assert_eq!(one(vec![0xBB]), Err(VeinError::ReadFail));
        // 識別子が見つからないまま前置きが長すぎる
        assert_eq!(one(vec![0x11; MAX_GARBAGE + 3]), Err(VeinError::ReadFail));
    }

    #[test]
    fn capture_clear_errors() {
        let two = |r: Option<Vec<u8>>| run(&mut FakePort::new(vec![connected(), r]));
        assert_eq!(two(None), Err(VeinError::Timeout));
        assert_eq!(two(Some(reply(CMD_CONNECTION, &[0]))), Err(VeinError::ReadFail));
        assert_eq!(two(Some(SPEC_CONNECT_RECV[..5].to_vec())), Err(VeinError::ReadFail));
        let mut port = FailAt(FakePort::new(vec![connected()]), 2);
        assert_eq!(run(&mut port), Err(VeinError::ReadFail));
    }

    #[test]
    fn capture_enroll_errors() {
        let three = |r: Option<Vec<u8>>| run(&mut FakePort::new(vec![connected(), cleared(), r]));
        assert_eq!(three(None), Err(VeinError::Timeout));
        assert_eq!(
            three(Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]))),
            Err(VeinError::NoFinger)
        );
        assert_eq!(
            three(Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, 0x0D]))),
            Err(VeinError::Rc(0x0D))
        );
        assert_eq!(three(Some(reply(CMD_ENROLL, &[0x42]))), Err(VeinError::Rc(0x42)));
        assert_eq!(three(Some(reply(CMD_CONNECTION, &[0]))), Err(VeinError::ReadFail));
        assert_eq!(three(Some(SPEC_CONNECT_RECV[..3].to_vec())), Err(VeinError::ReadFail));
        let mut port = FailAt(FakePort::new(vec![connected(), cleared()]), 3);
        assert_eq!(run(&mut port), Err(VeinError::ReadFail));
    }

    /// 撮り直し 1 回ぶんの応答 (本番 2026-12-13 の並び): 離して (0x21) → 撮れない (`01 code`) → 置いて (0x20)
    fn retry_cycle(cmd: u8, code: u8) -> Vec<u8> {
        let mut v = reply(cmd, &[XG_RELEASE_FINGER]);
        v.extend(reply(cmd, &[XG_ERR_FAIL, code]));
        v.extend(reply(cmd, &[XG_INPUT_FINGER]));
        v
    }

    #[test]
    fn capture_fails_on_the_first_retry_and_drains_the_rest() {
        // 置く → 撮れない (01 11) → (モジュールは撮り直すが待たない) 置いて → 離して → 完了 は黙って読み捨てる
        let mut e = reply(CMD_ENROLL, &[XG_INPUT_FINGER]);
        e.extend(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_NO_VEIN]));
        e.extend(reply(CMD_ENROLL, &[XG_INPUT_FINGER]));
        e.extend(reply(CMD_ENROLL, &[XG_RELEASE_FINGER]));
        e.extend(reply(CMD_ENROLL, &[XG_ERR_SUCCESS, 1]));
        let mut port = FakePort::new(vec![connected(), cleared(), Some(e)]);
        let mut prompts = Vec::new();
        let got = capture(&mut port, &Timeouts::DEFAULT, &mut |p| prompts.push(p));
        assert_eq!(got, Err(VeinError::Rc(XG_ERR_NO_VEIN)));
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Retry(XG_ERR_NO_VEIN)]);
        // 残りの応答は読み切った (次の命令に当たらない)。読み出しには進まない
        assert!(port.rx.is_empty());
        assert_eq!(port.sent.len(), 3);
    }

    #[test]
    fn one_template_enroll_stops_at_the_first_retry_of_the_production_sequence() {
        // 2026-12-13 07:32 本番の並び: 置いて → (離して → 01 11 → 置いて) が 3 回 → 指の待ちの時間切れ (01 0B)。
        // 最初の撮り直しで失敗 (RC=11)。鳴るのは撮り直しの案内 1 回だけ — 撮り直しの前の「離して」と、
        // 撮り直しの後の「置いて」(もう一度置いて) は渡さない
        let mut e = reply(CMD_ENROLL, &[XG_INPUT_FINGER]);
        for _ in 0..3 {
            e.extend(retry_cycle(CMD_ENROLL, XG_ERR_NO_VEIN));
        }
        e.extend(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]));
        let mut port = FakePort::new(vec![connected(), cleared(), Some(e)]);
        let mut prompts = Vec::new();
        let got = enroll(&mut port, &Timeouts::DEFAULT, 17, 1, &mut |p| prompts.push(p));
        assert_eq!(got, Err(VeinError::Rc(XG_ERR_NO_VEIN)));
        assert_eq!(err_line(got.unwrap_err()), "ERR VEIN RC=11");
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Retry(XG_ERR_NO_VEIN)]);
        assert!(port.rx.is_empty());
        // 接続 → 削除 → 登録。読み出しも、撮り直しの後の削除もしない
        assert_eq!(port.sent.len(), 3);
        assert_eq!(port.sent[2][6 + 10], ENROLL_RETRIES);
    }

    #[test]
    fn production_enroll_also_stops_at_the_first_retry() {
        // 2 枚以上の登録も撮り直さない。1 枚目が撮れた後の「離して」と 2 枚目の「もう一度置いて」は今までどおり。
        // 2 枚目の撮り直しの「離して」は渡さない
        let mut e = reply(CMD_ENROLL, &[XG_INPUT_FINGER]);
        e.extend(reply(CMD_ENROLL, &[XG_RELEASE_FINGER]));
        e.extend(reply(CMD_ENROLL, &[XG_INPUT_FINGER]));
        e.extend(retry_cycle(CMD_ENROLL, XG_ERR_NO_SAME_FINGER));
        e.extend(reply(CMD_ENROLL, &[XG_RELEASE_FINGER]));
        e.extend(reply(CMD_ENROLL, &[XG_ERR_SUCCESS, 2]));
        let mut port = FakePort::new(vec![cleared(), Some(e)]);
        let mut prompts = Vec::new();
        let got = enroll_id(&mut port, &Timeouts::DEFAULT, 10, 2, &mut |p| prompts.push(p));
        assert_eq!(got, Err(VeinError::Rc(XG_ERR_NO_SAME_FINGER)));
        assert_eq!(
            prompts,
            vec![Prompt::Place, Prompt::Release, Prompt::Replace(2), Prompt::Retry(XG_ERR_NO_SAME_FINGER)]
        );
        assert!(port.rx.is_empty());
        assert_eq!(port.sent[1][6 + 10], ENROLL_RETRIES);
    }

    #[test]
    fn release_without_a_following_reply_is_passed_on() {
        // 「離して」の後が静か: 「離して」は渡す (撮れた)。その後の待ちは今までどおり時間切れ
        let mut prompts = Vec::new();
        let mut push = |p| prompts.push(p);
        let mut port = FakePort::new(vec![cleared(), Some(reply(CMD_ENROLL, &[XG_RELEASE_FINGER]))]);
        let got = enroll_id(&mut port, &Timeouts::DEFAULT, 10, 1, &mut push);
        assert_eq!(got, Err(VeinError::Timeout));
        // 「離して」の後が壊れている (何も渡さない)
        let mut e = reply(CMD_ENROLL, &[XG_RELEASE_FINGER]);
        e.extend(&PREFIX);
        let mut port = FakePort::new(vec![cleared(), Some(e)]);
        let got = enroll_id(&mut port, &Timeouts::DEFAULT, 10, 1, &mut push);
        assert_eq!(got, Err(VeinError::ReadFail));
        assert_eq!(prompts, vec![Prompt::Release]);
        // 「離して」の後が別の命令の応答なら撮り直しではない (「離して」は渡し、その応答で失敗)
        let mut e = reply(CMD_ENROLL, &[XG_RELEASE_FINGER]);
        e.extend(reply(CMD_VERIFY, &[XG_ERR_FAIL, XG_ERR_NO_VEIN]));
        let mut port = FakePort::new(vec![cleared(), Some(e)]);
        let mut prompts = Vec::new();
        let got = enroll_id(&mut port, &Timeouts::DEFAULT, 10, 1, &mut |p| prompts.push(p));
        assert_eq!(got, Err(VeinError::ReadFail));
        assert_eq!(prompts, vec![Prompt::Release]);
    }

    #[test]
    fn draining_after_a_retry_ends_on_silence_garbage_or_the_prompt_limit() {
        // 撮り直しの後に何も来ない・別の命令の応答・途中経過が上限まで続く — どれも撮り直しのコードで終わる
        let only_retry = reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_NO_SAME_FINGER]);
        let mut other = only_retry.clone();
        other.extend(reply(CMD_VERIFY, &[XG_INPUT_FINGER]));
        let mut endless = only_retry.clone();
        for _ in 0..=MAX_PROMPTS {
            endless.extend(reply(CMD_ENROLL, &[XG_INPUT_FINGER]));
        }
        for e in [only_retry, other, endless] {
            let mut port = FakePort::new(vec![connected(), cleared(), Some(e)]);
            let mut n = 0;
            let got = capture(&mut port, &Timeouts::DEFAULT, &mut |_| n += 1);
            assert_eq!(got, Err(VeinError::Rc(XG_ERR_NO_SAME_FINGER)));
            assert_eq!(n, 1);
        }
    }

    #[test]
    fn capture_endless_prompts_is_read_fail() {
        let prompts: Vec<u8> = (0..=MAX_PROMPTS)
            .flat_map(|_| reply(CMD_ENROLL, &[XG_INPUT_FINGER]))
            .collect();
        let mut port = FakePort::new(vec![connected(), cleared(), Some(prompts)]);
        let mut n = 0;
        let got = capture(&mut port, &Timeouts::DEFAULT, &mut |_| n += 1);
        assert_eq!(got, Err(VeinError::ReadFail));
        assert_eq!(n, MAX_PROMPTS + 1);
    }

    #[test]
    fn capture_read_enroll_errors() {
        let four = |r: Option<Vec<u8>>| {
            run(&mut FakePort::new(vec![connected(), cleared(), enrolled(), r]))
        };
        assert_eq!(
            four(Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x07]))),
            Err(VeinError::Rc(0x07))
        );
        assert_eq!(four(None), Err(VeinError::Timeout));
        // 大きさ 0 / 上限超え
        assert_eq!(four(size(0)), Err(VeinError::ReadFail));
        assert_eq!(four(size(CHARA_MAX + 1)), Err(VeinError::ReadFail));
    }

    /// 合成の 0xBDBD 特徴量 (本物の指のデータは使わない — 公開 repo)。`seed` で模様を変えた
    /// 平面を vein-match-search の `make_entry` で詰め、先頭 0x448 バイトを特徴量とする
    /// (登録データの中の件と同じ書き方なので、テンプレートに包んで取り出すと同じに戻る)
    fn synth_chara(seed: usize) -> [u8; CHARA_LEN] {
        let mut plane = [0u8; vein_match::PLANE_LEN];
        for (i, v) in plane.iter_mut().enumerate() {
            *v = u8::from((i * 31 + seed * 17) % 7 < 3);
        }
        let entry = vein_match_search::make_entry(&plane);
        let mut c = [0u8; CHARA_LEN];
        c.copy_from_slice(&entry[..CHARA_LEN]);
        c
    }

    /// 合成の特徴量からモジュールと同じ包み (mode 1 = AES のみ) の登録データを組む
    fn synth_enroll(charas: &[&[u8]]) -> Vec<u8> {
        vein_match_search::create_template(charas, 0, 0, 1, &[]).unwrap()
    }

    #[test]
    fn extract_chara_returns_the_single_bdbd() {
        let c = synth_chara(1);
        assert!(vein_match::load(&c, CHARA_LEN as u32, &mut [0; vein_match::PLANE_LEN]).is_ok());
        let t = synth_enroll(&[&c]);
        assert_eq!(&t[..4], &[0xDE, 0xED, 0xDE, 0xED]);
        assert_eq!(t[6], 1); // AES の包み
        assert_eq!(extract_chara(&t), Ok(c));
        assert_eq!(chara_line(&c).len(), 11 + 2 * CHARA_LEN);
    }

    #[test]
    fn extract_chara_rejects_two_entries() {
        let t = synth_enroll(&[&synth_chara(1), &synth_chara(2)]);
        assert_eq!(extract_chara(&t), Err(VeinError::ReadFail));
    }

    #[test]
    fn extract_chara_rejects_zero_entries() {
        // 件数 0 の記録 (create_template は 0 件を組まないので、記録を直に作って包む)
        let mut rec = vec![0u8; vein_match_search::REC_SIZE];
        rec[..2].copy_from_slice(&vein_match_search::RECORD_MAGIC.to_le_bytes());
        rec[3] = 2;
        let t = vein_match_search::build_template(&rec, 0, 1, &[]).unwrap();
        assert_eq!(extract_chara(&t), Err(VeinError::ReadFail));
    }

    #[test]
    fn extract_chara_rejects_broken_input() {
        // 外側ヘッダでない (取り出し前の見本の形・空)
        assert_eq!(extract_chara(&sample_chara(0x40)), Err(VeinError::ReadFail));
        assert_eq!(extract_chara(&[]), Err(VeinError::ReadFail));
        // 記録の版違い
        let mut rec = vein_match_search::make_record(&[[0u8; vein_match::PLANE_LEN]], 0, 0).unwrap();
        rec[3] = 1;
        let t = vein_match_search::build_template(&rec, 0, 1, &[]).unwrap();
        assert_eq!(extract_chara(&t), Err(VeinError::ReadFail));
        // 未対応の層 (LZW)
        let mut t = synth_enroll(&[&synth_chara(3)]);
        t[6] = 4;
        assert_eq!(extract_chara(&t), Err(VeinError::ReadFail));
    }

    // ---- 試験用コマンド (VEIN TEST …) ----

    fn run_test_enroll(script: Vec<Option<Vec<u8>>>, id: u32) -> (Result<(), VeinError>, FakePort, Vec<Prompt>) {
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let r = test_enroll(&mut port, &Timeouts::DEFAULT, id, &mut |p| prompts.push(p));
        (r, port, prompts)
    }

    #[test]
    fn test_id_range() {
        assert_eq!(parse_test_id("2"), Some(2));
        assert_eq!(parse_test_id("9"), Some(9));
        // 1 (作業用)・範囲外・数字でないものは不可
        for bad in ["1", "0", "10", "", "-2", "+2", "2a", "a", " 2", "02x", "99999999999"] {
            assert_eq!(parse_test_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn test_enroll_sends_clear_then_enroll_for_the_id_and_leaves_it() {
        let script = vec![connected(), cleared(), enrolled()];
        let (r, port, prompts) = run_test_enroll(script, 3);
        assert_eq!(r, Ok(()));
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Release]);
        // 接続 → 削除(ID 3) → 登録(ID 3)。READ_ENROLL も最後の削除も送らない (モジュールに残す)
        assert_eq!(port.sent.len(), 3);
        assert_eq!(port.sent[0], SPEC_CONNECT_SEND.to_vec());
        assert_eq!(&port.sent[1][3..10], &[CMD_CLEAR_ENROLL, 0, 4, 3, 0, 0, 0]);
        assert_eq!(
            &port.sent[2][3..18],
            &[CMD_ENROLL, 0, 12, 3, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0]
        );
    }

    #[test]
    fn test_enroll_errors() {
        // モジュール無し
        let (r, _, _) = run_test_enroll(vec![None], 2);
        assert_eq!(r, Err(VeinError::NoModule));
        // 指が置かれず時間切れ
        let timeout = Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]));
        let (r, _, _) = run_test_enroll(vec![connected(), cleared(), timeout], 2);
        assert_eq!(r, Err(VeinError::NoFinger));
        // その他の失敗コード
        let fail = Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, 0x07]));
        let (r, _, _) = run_test_enroll(vec![connected(), cleared(), fail], 2);
        assert_eq!(r, Err(VeinError::Rc(0x07)));
        // 削除に応答が無い
        let (r, _, _) = run_test_enroll(vec![connected(), None], 2);
        assert_eq!(r, Err(VeinError::Timeout));
    }

    fn run_test_verify(
        script: Vec<Option<Vec<u8>>>,
        id: u32,
    ) -> (Result<[u8; DATA_LEN], VeinError>, FakePort, Vec<Prompt>) {
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let r = test_verify(&mut port, &Timeouts::DEFAULT, id, &mut |p| prompts.push(p));
        (r, port, prompts)
    }

    #[test]
    fn test_verify_success_returns_final_reply_after_prompts() {
        let mut v = reply(CMD_VERIFY, &[XG_INPUT_FINGER]);
        v.extend(reply(CMD_VERIFY, &[XG_RELEASE_FINGER]));
        v.extend(reply(CMD_VERIFY, &[XG_ERR_SUCCESS, 5, 0x12, 0x34]));
        let (r, port, prompts) = run_test_verify(vec![connected(), Some(v)], 2);
        let data = r.unwrap();
        assert_eq!(&data[..4], &[XG_ERR_SUCCESS, 5, 0x12, 0x34]);
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Release]);
        // 接続 → VERIFY(ID 2、引数は ID の LE 4 バイトだけ)
        assert_eq!(port.sent.len(), 2);
        assert_eq!(&port.sent[1][3..10], &[CMD_VERIFY, 0, 4, 2, 0, 0, 0]);
    }

    #[test]
    fn test_verify_failure_codes_are_returned_not_errors() {
        // 不一致などの失敗コード (01 xx) は最終応答としてそのまま返す (RC=01 で出る)
        let fail = Some(reply(CMD_VERIFY, &[XG_ERR_FAIL, 0x08]));
        let (r, _, _) = run_test_verify(vec![connected(), fail], 2);
        assert_eq!(r.unwrap()[..2], [XG_ERR_FAIL, 0x08]);
        // 撮り直し (01 11) は待たない: 照合も最初の撮り直しで失敗 (RC=11)。モジュールの残りは読み捨てる
        let mut v = retry_cycle(CMD_VERIFY, XG_ERR_NO_VEIN);
        v.extend(reply(CMD_VERIFY, &[XG_ERR_SUCCESS]));
        let (r, _, prompts) = run_test_verify(vec![connected(), Some(v)], 2);
        assert_eq!(r, Err(VeinError::Rc(XG_ERR_NO_VEIN)));
        assert_eq!(prompts, vec![Prompt::Retry(XG_ERR_NO_VEIN)]);
    }

    #[test]
    fn test_verify_unsupported_timeout_and_errors() {
        let unsupported = Some(reply(CMD_VERIFY, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]));
        let (r, _, _) = run_test_verify(vec![connected(), unsupported], 2);
        assert_eq!(r, Err(VeinError::Unsupported));
        let timeout = Some(reply(CMD_VERIFY, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]));
        let (r, _, _) = run_test_verify(vec![connected(), timeout], 2);
        assert_eq!(r, Err(VeinError::NoFinger));
        let (r, _, _) = run_test_verify(vec![connected(), None], 2);
        assert_eq!(r, Err(VeinError::Timeout));
        // 別コマンドの応答
        let other = Some(reply(CMD_ENROLL, &[XG_ERR_SUCCESS]));
        let (r, _, _) = run_test_verify(vec![connected(), other], 2);
        assert_eq!(r, Err(VeinError::ReadFail));
        // 途中経過が止まらない
        let endless: Vec<u8> = (0..=MAX_PROMPTS)
            .flat_map(|_| reply(CMD_VERIFY, &[XG_INPUT_FINGER]))
            .collect();
        let (r, _, _) = run_test_verify(vec![connected(), Some(endless)], 2);
        assert_eq!(r, Err(VeinError::ReadFail));
    }

    #[test]
    fn clear_sends_clear_for_the_id() {
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_CLEAR_ENROLL, &[XG_ERR_SUCCESS]))]);
        assert_eq!(clear(&mut port, &Timeouts::DEFAULT, 4), Ok(()));
        assert_eq!(&port.sent[1][3..10], &[CMD_CLEAR_ENROLL, 0, 4, 4, 0, 0, 0]);
        // 未登録などの失敗コードは Rc で返す
        let mut port = FakePort::new(vec![connected(), cleared()]);
        assert_eq!(clear(&mut port, &Timeouts::DEFAULT, 4), Err(VeinError::Rc(0x07)));
        let mut port = FakePort::new(vec![connected(), None]);
        assert_eq!(clear(&mut port, &Timeouts::DEFAULT, 4), Err(VeinError::Timeout));
        let mut port = FakePort::new(vec![None]);
        assert_eq!(clear(&mut port, &Timeouts::DEFAULT, 4), Err(VeinError::NoModule));
    }

    #[test]
    fn test_lines() {
        assert_eq!(test_enrolled_line(2), "VEIN TEST ENROLLED 2");
        assert_eq!(test_cleared_line(9), "VEIN TEST CLEARED 9");
        assert_eq!(
            test_verify_line(2, &[0x00, 0x05, 0xAB]),
            "VEIN TEST VERIFY 2 RC=00 DATA=05AB"
        );
        assert_eq!(test_verify_line(3, &[0x01]), "VEIN TEST VERIFY 3 RC=01 DATA=");
        // DATA は先頭 32 バイト (64 文字) で切る
        let long: Vec<u8> = (0..100u8).collect();
        let line = test_verify_line(2, &long);
        let data = line.rsplit("DATA=").next().unwrap();
        assert_eq!(data.len(), VERIFY_DATA_MAX * 2);
        assert!(data.starts_with("0102030405"));
        assert_eq!(VeinError::Unsupported.reason(), "UNSUPPORTED");
        assert_eq!(err_line(VeinError::Unsupported), "ERR VEIN UNSUPPORTED");
    }

    fn ack_write(ok: bool) -> Option<Vec<u8>> {
        let rc = if ok { XG_ERR_SUCCESS } else { XG_ERR_FAIL };
        Some(reply(CMD_WRITE_DATA, &[rc]))
    }

    fn write_ready() -> Option<Vec<u8>> {
        Some(reply(CMD_WRITE_ENROLL, &[XG_ERR_SUCCESS]))
    }

    #[test]
    fn test_verify_id_zero_is_one_to_n() {
        // ID 0 = 1:N (§2.2.21)。送る bData は ID の LE 4 バイト (00 00 00 00)、
        // 成功の応答の bData[1..5] (LE) が当たった ID
        let v = reply(CMD_VERIFY, &[XG_ERR_SUCCESS, 7, 0, 0, 0]);
        let (r, port, _) = run_test_verify(vec![connected(), Some(v)], 0);
        let data = r.unwrap();
        assert_eq!(&port.sent[1][3..10], &[CMD_VERIFY, 0, 4, 0, 0, 0, 0]);
        assert_eq!(test_verify_line(0, &data), "VEIN TEST VERIFY 0 RC=00 DATA=070000000000000000000000000000");
    }

    #[test]
    fn test_capacity_reads_users_and_max() {
        let mut d = [0u8; 13];
        d[0] = XG_ERR_SUCCESS;
        d[1..5].copy_from_slice(&2u32.to_le_bytes());
        d[9..13].copy_from_slice(&0x0102u32.to_le_bytes());
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_ENROLL_INFO, &d))]);
        assert_eq!(test_capacity(&mut port, &Timeouts::DEFAULT), Ok((2, 0x0102)));
        // 接続 → GET_ENROLL_INFO (bData 無し)
        assert_eq!(port.sent.len(), 2);
        assert_eq!(port.sent[1], command(CMD_GET_ENROLL_INFO, &[]).to_vec());
        // 失敗コードは Rc、応答が無ければ Timeout、モジュールが居なければ NoModule
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_ENROLL_INFO, &[XG_ERR_FAIL, 0x07]))]);
        assert_eq!(test_capacity(&mut port, &Timeouts::DEFAULT), Err(VeinError::Rc(0x07)));
        let mut port = FakePort::new(vec![connected(), None]);
        assert_eq!(test_capacity(&mut port, &Timeouts::DEFAULT), Err(VeinError::Timeout));
        let mut port = FakePort::new(vec![None]);
        assert_eq!(test_capacity(&mut port, &Timeouts::DEFAULT), Err(VeinError::NoModule));
        assert_eq!(test_capacity_line(2, 500), "VEIN TEST CAPACITY USERS=2 MAX=500");
    }

    #[test]
    fn test_image_reads_size_then_pixels_in_chunks() {
        let (w, h) = (40u16, 30u16);
        let img: Vec<u8> = (0..usize::from(w) * usize::from(h)).map(|i| i as u8).collect();
        let mut script = vec![connected()];
        let mut r = reply(CMD_READ_IMAGE, &[XG_INPUT_FINGER]);
        r.extend(reply(CMD_READ_IMAGE, &[XG_ERR_SUCCESS, w as u8, (w >> 8) as u8, h as u8, (h >> 8) as u8]));
        script.push(Some(r));
        for (off, len) in chunks(img.len()) {
            script.push(Some(chunk(&img[off..off + len])));
        }
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let got = test_image(&mut port, &Timeouts::DEFAULT, &mut |p| prompts.push(p)).unwrap();
        assert_eq!(got, (w, h, img.clone()));
        assert_eq!(prompts, vec![Prompt::Place]);
        // 接続 → READ_IMAGE (bData 6 バイトの 0) → READ_DATA 種別 0x24 ×3 (1200 = 512 + 512 + 176)
        assert_eq!(port.sent[1], command(CMD_READ_IMAGE, &[0u8; 6]).to_vec());
        assert_eq!(port.sent[2], read_data_request(CMD_READ_DATA, CMD_READ_IMAGE, 0, 512).to_vec());
        assert_eq!(port.sent[4], read_data_request(CMD_READ_DATA, CMD_READ_IMAGE, 1024, 176).to_vec());
        assert_eq!(port.sent.len(), 5);

        let lines = image_lines(w, h, &img);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("VEIN TEST IMAGE 0 000102"));
        assert!(lines[1].starts_with("VEIN TEST IMAGE 1024 "));
        assert_eq!(lines[1].len(), "VEIN TEST IMAGE 1024 ".len() + 176 * 2);
        assert_eq!(lines[2], "VEIN TEST IMAGE END 40 30 1200");
    }

    #[test]
    fn test_image_errors() {
        // 途中経過は数えるだけ (どの台本も 1 回は「置いて」を挟む)
        let mut prompts = 0;
        let mut run = |script: Vec<Option<Vec<u8>>>| {
            let mut port = FakePort::new(script);
            test_image(&mut port, &Timeouts::DEFAULT, &mut |_| prompts += 1)
        };
        let fin = |final_reply: &[u8]| {
            let mut r = reply(CMD_READ_IMAGE, &[XG_INPUT_FINGER]);
            r.extend(reply(CMD_READ_IMAGE, final_reply));
            vec![connected(), Some(r)]
        };
        assert_eq!(run(fin(&[XG_ERR_FAIL, XG_ERR_NO_SUPPORT])), Err(VeinError::Unsupported));
        assert_eq!(run(fin(&[XG_ERR_FAIL, 0x05])), Err(VeinError::Rc(0x05)));
        assert_eq!(run(fin(&[0x42])), Err(VeinError::Rc(0x42)));
        // 幅 × 高さが 0、または上限を超える
        assert_eq!(run(fin(&[XG_ERR_SUCCESS, 0, 0, 240, 0])), Err(VeinError::ReadFail));
        assert_eq!(run(fin(&[XG_ERR_SUCCESS, 0xFF, 0xFF, 0xFF, 0xFF])), Err(VeinError::ReadFail));
        // 塊が読めない
        let mut script = fin(&[XG_ERR_SUCCESS, 4, 0, 1, 0]);
        script.extend([None, None, None]);
        assert_eq!(run(script), Err(VeinError::ReadFail));
        // 応答が無い / モジュールが居ない
        assert_eq!(run(vec![connected(), None]), Err(VeinError::Timeout));
        assert_eq!(run(vec![None]), Err(VeinError::NoModule));
        assert_eq!(prompts, 6);
    }

    #[test]
    fn test_raw_sends_bytes_verbatim_and_returns_whatever_comes_back() {
        // 応答は 7 バイトずつ分けて届く (FakePort)。全部つないで返す
        let frame = vec![0xEF, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x00, 0x03, 0x01, 0x00, 0x05];
        let answer: Vec<u8> = (0u8..20).collect();
        let mut port = FakePort::new(vec![Some(answer.clone())]);
        let one = [frame.clone()];
        assert_eq!(test_raw(&mut port, &Timeouts::DEFAULT, 1000, &one, 20), Ok(answer.clone()));
        // 接続もせず、送ったのはそのままの 1 回だけ。枠が 1 つなら間隔は置かない
        assert_eq!(port.sent, vec![frame.clone()]);
        assert_eq!(port.discards, 1);
        assert_eq!(port.pauses, Vec::<u32>::new());
        // 枠が複数なら、枠の間にだけ間隔を置いて順に送る。0 なら置かない
        let three = [vec![1], vec![2, 3], vec![4]];
        let mut port = FakePort::new(vec![]);
        assert_eq!(test_raw(&mut port, &Timeouts::DEFAULT, 0, &three, 15), Ok(vec![]));
        assert_eq!(port.sent, three.to_vec());
        assert_eq!(port.pauses, vec![15, 15]);
        let mut port = FakePort::new(vec![]);
        assert_eq!(test_raw(&mut port, &Timeouts::DEFAULT, 0, &three, 0), Ok(vec![]));
        assert_eq!(port.pauses, Vec::<u32>::new());
        assert_eq!(raw_gap_line(15), "VEIN TEST RAWGAP 15");
        assert_eq!(test_raw_line(&answer[..3]), "VEIN TEST RAW RX=000102");
        // 何も返らなければ空
        let mut port = FakePort::new(vec![None]);
        assert_eq!(test_raw(&mut port, &Timeouts::DEFAULT, 1000, &one, 0), Ok(vec![]));
        assert_eq!(test_raw_line(&[]), "VEIN TEST RAW RX=");
        // 長い応答は RECORD_LINE_MAX で打ち切る
        let mut port = FakePort::new(vec![Some(vec![0xAA; RECORD_LINE_MAX + 50])]);
        port.max_per_recv = 300;
        assert_eq!(test_raw(&mut port, &Timeouts::DEFAULT, 1000, &one, 0).unwrap().len(), RECORD_LINE_MAX);
        // 送れなければ ReadFail
        let mut port = FakePort::new(vec![]);
        port.send_ok = false;
        assert_eq!(test_raw(&mut port, &Timeouts::DEFAULT, 1000, &one, 0), Err(VeinError::ReadFail));
    }

    #[test]
    fn raw_queue_joins_then_empties_and_refuses_overflow() {
        let mut q = RawQueue::default();
        assert_eq!(q.push(&[1, 2]), Ok(2));
        assert_eq!(q.push(&[3]), Ok(3));
        assert_eq!(raw_queue_line(3), "VEIN TEST RAWQ 3");
        // RAW の分を後ろにつなぎ、空になる
        assert_eq!(q.take_with(&[9]), vec![vec![1, 2], vec![3], vec![9]]);
        assert_eq!(q.take_with(&[]), vec![Vec::<u8>::new()]);
        // 上限ちょうどは入る。超えたら全部捨てる
        assert_eq!(q.push(&vec![0; RAW_QUEUE_MAX]), Ok(RAW_QUEUE_MAX));
        assert_eq!(
            q.push(&[0]),
            Err(format!("ERR VEIN: RAWQ は合わせて {RAW_QUEUE_MAX} バイトまでです (ためた分は捨てた)"))
        );
        assert_eq!(q.take_with(&[7]), vec![vec![7]]);
    }

    #[test]
    fn test_sysinfo_returns_the_data_part_as_is() {
        let d = [XG_ERR_SUCCESS, 0x12, 0x34, 0x02, 0x00, 0xAB];
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_SYSTEM_INFO, &d))]);
        let got = test_sysinfo(&mut port, &Timeouts::DEFAULT).unwrap();
        assert_eq!(&got[..6], &d);
        // 接続 → GET_SYSTEM_INFO (bData 無し)
        assert_eq!(port.sent.len(), 2);
        assert_eq!(port.sent[1], command(CMD_GET_SYSTEM_INFO, &[]).to_vec());
        assert_eq!(
            test_sysinfo_line(&got),
            format!("VEIN TEST SYSINFO RC=00 DATA=12340200AB{}", "00".repeat(DATA_LEN - 6))
        );
        // 失敗コードも解釈せずに返す。非対応だけは Unsupported、応答が無ければ Timeout、モジュールが居なければ NoModule
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_FAIL, 0x05]))]);
        assert_eq!(&test_sysinfo(&mut port, &Timeouts::DEFAULT).unwrap()[..2], &[XG_ERR_FAIL, 0x05]);
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]))]);
        assert_eq!(test_sysinfo(&mut port, &Timeouts::DEFAULT), Err(VeinError::Unsupported));
        let mut port = FakePort::new(vec![connected(), None]);
        assert_eq!(test_sysinfo(&mut port, &Timeouts::DEFAULT), Err(VeinError::Timeout));
        let mut port = FakePort::new(vec![None]);
        assert_eq!(test_sysinfo(&mut port, &Timeouts::DEFAULT), Err(VeinError::NoModule));
    }

    fn chunk_cmd(id: u32, offset: usize, data: &[u8]) -> WriteCommand {
        WriteCommand::Chunk { id, offset, data: data.to_vec(), study: false }
    }

    fn end_cmd(id: u32) -> WriteCommand {
        WriteCommand::End { id, study: false }
    }

    fn study_end(id: u32) -> WriteCommand {
        WriteCommand::End { id, study: true }
    }

    fn write_t(slot: &mut Option<TemplateAssembler>, port: &mut dyn Port, cmd: WriteCommand) -> Result<String, VeinError> {
        sync_write(slot, port, &Timeouts::DEFAULT, cmd)
    }

    #[test]
    fn sync_write_assembles_lines_then_writes_on_end() {
        let data = sample_chara(300);
        let mut slot = None;
        let mut port = FakePort::new(vec![connected(), write_ready(), ack_write(true)]);
        assert_eq!(
            write_t(&mut slot, &mut port, chunk_cmd(5, 0, &data[..192])).as_deref(),
            Ok("VEIN SYNC WRITE 5 192")
        );
        assert_eq!(
            write_t(&mut slot, &mut port, chunk_cmd(5, 192, &data[192..])).as_deref(),
            Ok("VEIN SYNC WRITE 5 300")
        );
        // 塊の間はモジュールに触らない
        assert!(port.sent.is_empty());
        assert_eq!(
            write_t(&mut slot, &mut port, end_cmd(5)).as_deref(),
            Ok("VEIN SYNC WRITTEN 5 300")
        );
        assert!(slot.is_none());
        assert_eq!(
            port.sent[1],
            command(CMD_WRITE_ENROLL, &[5, 0, 0, 0, 0x2C, 0x01, 0, 0]).to_vec()
        );
        let mut want = read_data_request(CMD_WRITE_DATA, CMD_WRITE_ENROLL, 0, 300).to_vec();
        want.extend_from_slice(&data);
        want.extend_from_slice(&checksum(&data).to_le_bytes());
        assert_eq!(port.sent[2], want);
    }

    #[test]
    fn sync_write_sequence_errors_discard_the_buffer() {
        let magic = TEMPLATE_MAGIC;
        let mut port = FakePort::new(vec![]);
        // 飛び・重なり・最初が 0 でない・END だけ・別の ID の END は WRITE_SEQ で、組み立て中を捨てる
        let mut slot = None;
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, chunk_cmd(5, 8, &magic)), Err(VeinError::WriteSeq));
        assert!(slot.is_none());
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, chunk_cmd(5, 2, &magic)), Err(VeinError::WriteSeq));
        assert_eq!(write_t(&mut slot, &mut port, chunk_cmd(5, 4, &magic)), Err(VeinError::WriteSeq));
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::WriteSeq));
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, chunk_cmd(6, 4, &magic)), Err(VeinError::WriteSeq));
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(6)), Err(VeinError::WriteSeq));
        // offset 0 は組み立てを最初からやり直す (別の ID でも)
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(
            write_t(&mut slot, &mut port, chunk_cmd(6, 0, &[1, 2])).as_deref(),
            Ok("VEIN SYNC WRITE 6 2")
        );
        assert_eq!(slot.as_ref().map(|a| a.id), Some(6));
        assert!(port.sent.is_empty());
    }

    #[test]
    fn sync_write_limits_size_and_checks_header() {
        let mut port = FakePort::new(vec![]);
        let mut slot = None;
        // CHARA_MAX ちょうどまでは受け、1 バイトでも超えたら WRITE_TOO_BIG
        let block = vec![0u8; WRITE_LINE_MAX];
        let mut offset = 0;
        while offset + WRITE_LINE_MAX <= CHARA_MAX {
            write_t(&mut slot, &mut port, chunk_cmd(5, offset, &block)).unwrap();
            offset += WRITE_LINE_MAX;
        }
        let rest = CHARA_MAX - offset;
        assert_eq!(
            write_t(&mut slot, &mut port, chunk_cmd(5, offset, &vec![0u8; rest])).as_deref(),
            Ok(format!("VEIN SYNC WRITE 5 {CHARA_MAX}").as_str())
        );
        assert_eq!(
            write_t(&mut slot, &mut port, chunk_cmd(5, CHARA_MAX, &[0])),
            Err(VeinError::WriteTooBig)
        );
        assert!(slot.is_none());
        // 先頭が DE ED DE ED でなければ書かない (モジュールに触らない) / 短すぎても同じ
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &[0xDE, 0xED, 0xDE, 0xEE])).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::WriteHeader));
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &[0xDE, 0xED])).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::WriteHeader));
        assert!(port.sent.is_empty());
    }

    #[test]
    fn sync_write_end_reports_module_errors() {
        let magic = TEMPLATE_MAGIC;
        let mut slot = None;
        let mut port = FakePort::new(vec![None]);
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::NoModule));
        assert!(slot.is_none());
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_WRITE_ENROLL, &[XG_ERR_FAIL, 0x04]))]);
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::Rc(0x04)));
    }

    #[test]
    fn write_command_debug_hides_the_data() {
        let c = chunk_cmd(5, 192, &[0xDE, 0xED, 0xCA, 0xFE]);
        let text = format!("{c:?} {:?}", end_cmd(5));
        assert_eq!(text, "Chunk(id=5, offset=192, len=4) End(id=5)");
        let c = study_cmd(5, 192, &[0xDE, 0xED, 0xCA, 0xFE]);
        let text = format!("{c:?} {:?}", study_end(5));
        assert_eq!(text, "Chunk(id=5, offset=192, len=4, STUDY) End(id=5, STUDY)");
        assert_eq!(WRITE_LINE_MAX * 2, 384);
    }

    fn study_cmd(id: u32, offset: usize, data: &[u8]) -> WriteCommand {
        WriteCommand::Chunk { id, offset, data: data.to_vec(), study: true }
    }

    /// `data` を WRITE_LINE_MAX ずつ STUDY の塊で足す。戻り値は最後の応答
    fn push_study(slot: &mut Option<TemplateAssembler>, id: u32, data: &[u8]) -> Result<String, VeinError> {
        let mut last = String::new();
        for (i, part) in data.chunks(WRITE_LINE_MAX).enumerate() {
            last = write_t(slot, &mut FakePort::new(vec![]), study_cmd(id, i * WRITE_LINE_MAX, part))?;
        }
        Ok(last)
    }

    #[test]
    fn sync_write_study_limits_are_study_read_max_and_study_write_min() {
        assert_eq!(STUDY_WRITE_MIN, 16208);
        // STUDY は CHARA_MAX を超えて STUDY_READ_MAX ちょうどまで受け、1 バイトでも超えたら WRITE_TOO_BIG
        let mut slot = None;
        assert_eq!(
            push_study(&mut slot, 5, &sample_chara(STUDY_READ_MAX)).as_deref(),
            Ok(format!("VEIN SYNC WRITE 5 {STUDY_READ_MAX}").as_str())
        );
        assert_eq!(
            write_t(&mut slot, &mut FakePort::new(vec![]), study_cmd(5, STUDY_READ_MAX, &[0])),
            Err(VeinError::WriteTooBig)
        );
        assert!(slot.is_none());
        // STUDY 無しは今までどおり CHARA_MAX を超えたら WRITE_TOO_BIG
        let mut slot = assembled(5, &sample_chara(CHARA_MAX));
        assert_eq!(
            write_t(&mut slot, &mut FakePort::new(vec![]), chunk_cmd(5, CHARA_MAX, &[0])),
            Err(VeinError::WriteTooBig)
        );
        // 下限に 1 バイト足りなければ END STUDY で WRITE_TOO_SMALL (モジュールに触らない)
        let mut slot = None;
        push_study(&mut slot, 5, &sample_chara(STUDY_WRITE_MIN - 1)).unwrap();
        let mut port = FakePort::new(vec![]);
        assert_eq!(
            write_t(&mut slot, &mut port, study_end(5)),
            Err(VeinError::WriteTooSmall)
        );
        assert!(slot.is_none());
        assert!(port.sent.is_empty());
        // 先頭が DE ED DE ED でなければ WRITE_HEADER (大きさより先に見る)
        let mut bad = sample_chara(STUDY_WRITE_MIN);
        bad[3] = 0xEE;
        push_study(&mut slot, 5, &bad).unwrap();
        assert_eq!(
            write_t(&mut slot, &mut port, study_end(5)),
            Err(VeinError::WriteHeader)
        );
        assert!(port.sent.is_empty());
        assert_eq!(err_line(VeinError::WriteTooSmall), "ERR VEIN WRITE_TOO_SMALL");
    }

    #[test]
    fn sync_write_study_end_writes_the_whole_record() {
        // 実機の覚えがある枠の大きさ 16252 (0x3F7C) を WRITE_ENROLL でそのまま書く (512 ずつ 32 塊)
        let data = sample_chara(16252);
        let mut slot = None;
        push_study(&mut slot, 42, &data).unwrap();
        let mut script = vec![connected(), write_ready()];
        script.extend((0..32).map(|_| ack_write(true)));
        let mut port = FakePort::new(script);
        assert_eq!(
            write_t(&mut slot, &mut port, study_end(42)).as_deref(),
            Ok("VEIN SYNC WRITTEN 42 16252")
        );
        assert!(slot.is_none());
        assert_eq!(port.sent.len(), 34);
        assert_eq!(port.sent[1], command(CMD_WRITE_ENROLL, &[42, 0, 0, 0, 0x7C, 0x3F, 0, 0]).to_vec());
        let mut want = read_data_request(CMD_WRITE_DATA, CMD_WRITE_ENROLL, 31 * 512, 16252 - 31 * 512).to_vec();
        want.extend_from_slice(&data[31 * 512..]);
        want.extend_from_slice(&checksum(&data[31 * 512..]).to_le_bytes());
        assert_eq!(port.sent[33], want);
        // ちょうど下限でも書く
        let mut slot = None;
        push_study(&mut slot, 42, &sample_chara(STUDY_WRITE_MIN)).unwrap();
        let mut script = vec![connected(), write_ready()];
        script.extend((0..32).map(|_| ack_write(true)));
        let mut port = FakePort::new(script);
        assert_eq!(
            write_t(&mut slot, &mut port, study_end(42)).as_deref(),
            Ok(format!("VEIN SYNC WRITTEN 42 {STUDY_WRITE_MIN}").as_str())
        );
    }

    #[test]
    fn sync_write_study_and_plain_do_not_mix() {
        let magic = TEMPLATE_MAGIC;
        let mut port = FakePort::new(vec![]);
        // STUDY で始めて STUDY 無しで続ける / その逆は WRITE_SEQ (組み立て中を捨てる)
        let mut slot = None;
        write_t(&mut slot, &mut port, study_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, chunk_cmd(5, 4, &magic)), Err(VeinError::WriteSeq));
        assert!(slot.is_none());
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, study_cmd(5, 4, &magic)), Err(VeinError::WriteSeq));
        // STUDY の offset の飛びも WRITE_SEQ
        write_t(&mut slot, &mut port, study_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, study_cmd(5, 8, &magic)), Err(VeinError::WriteSeq));
        // 続けるのは STUDY のまま
        write_t(&mut slot, &mut port, study_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, study_cmd(5, 4, &magic)).as_deref(), Ok("VEIN SYNC WRITE 5 8"));
        // END の STUDY の有無が組み立てと違えば WRITE_SEQ
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::WriteSeq));
        write_t(&mut slot, &mut port, chunk_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, study_end(5)), Err(VeinError::WriteSeq));
        // STUDY の組み立て中に STUDY 無しの offset 0 は最初からやり直す
        write_t(&mut slot, &mut port, study_cmd(5, 0, &magic)).unwrap();
        assert_eq!(write_t(&mut slot, &mut port, chunk_cmd(5, 0, &[1, 2])).as_deref(), Ok("VEIN SYNC WRITE 5 2"));
        assert!(port.sent.is_empty());
    }

    #[test]
    fn write_errors_have_reasons() {
        assert_eq!(err_line(VeinError::WriteSeq), "ERR VEIN WRITE_SEQ");
        assert_eq!(err_line(VeinError::WriteTooBig), "ERR VEIN WRITE_TOO_BIG");
        assert_eq!(err_line(VeinError::WriteHeader), "ERR VEIN WRITE_HEADER");
    }

    // ---- 本番の口 (VEIN ENROLL / IDENTIFY / SYNC) ----

    /// VERIFY 1 回の送信に続けて届く応答: 置いて → 離して → 最終 (当たれば ID、`None` は不一致 01 0C)
    fn verified(hit: Option<u32>) -> Option<Vec<u8>> {
        let mut v = reply(CMD_VERIFY, &[XG_INPUT_FINGER]);
        v.extend(reply(CMD_VERIFY, &[XG_RELEASE_FINGER]));
        let last = match hit {
            Some(id) => {
                let mut d = vec![XG_ERR_SUCCESS];
                d.extend_from_slice(&id.to_le_bytes());
                d
            }
            None => vec![XG_ERR_FAIL, XG_ERR_VERIFY],
        };
        v.extend(reply(CMD_VERIFY, &last));
        Some(v)
    }

    fn cleared_ok() -> Option<Vec<u8>> {
        Some(reply(CMD_CLEAR_ENROLL, &[XG_ERR_SUCCESS]))
    }

    fn run_enroll(script: Vec<Option<Vec<u8>>>, id: u32) -> (Result<Vec<u8>, VeinError>, FakePort, Vec<Prompt>) {
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let r = enroll(&mut port, &Timeouts::DEFAULT, id, ENROLL_TEMPLATES_PRODUCTION, &mut |p| prompts.push(p));
        (r, port, prompts)
    }

    #[test]
    fn enroll_takes_the_chosen_number_of_templates() {
        // `VEIN ENROLL <id> 6`: bData[5] に 6 本、置き直しの合図は 2〜6
        let data = sample_chara(1100);
        let mut script = vec![connected(), cleared(), enrolled_n(ENROLL_TEMPLATES_MAX), size(1100)];
        for (off, len) in chunks(1100) {
            script.push(Some(chunk(&data[off..off + len])));
        }
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let r = enroll(&mut port, &Timeouts::DEFAULT, 17, ENROLL_TEMPLATES_MAX, &mut |p| prompts.push(p));
        assert_eq!(r, Ok(data));
        assert_eq!(port.sent[2][6 + 5], ENROLL_TEMPLATES_MAX);
        let replaced: Vec<u8> = prompts.iter().filter_map(|p| if let Prompt::Replace(k) = p { Some(*k) } else { None }).collect();
        assert_eq!(replaced, (2..=ENROLL_TEMPLATES_MAX).collect::<Vec<_>>());
    }

    #[test]
    fn enroll_takes_the_templates_then_reads_the_record() {
        let data = sample_chara(1100);
        let mut script = vec![connected(), cleared(), enrolled_production(), size(1100)];
        for (off, len) in chunks(1100) {
            script.push(Some(chunk(&data[off..off + len])));
        }
        let (r, port, prompts) = run_enroll(script, 17);
        assert_eq!(r, Ok(data));
        // 撮影: 2 枚目以降の「置いて」は置き直し (2, 3, …)。登録の後の確認の照合はしない
        let n = ENROLL_TEMPLATES_PRODUCTION;
        let mut want = vec![Prompt::Place, Prompt::Release];
        for k in 2..=n {
            want.extend([Prompt::Replace(k), Prompt::Release]);
        }
        assert_eq!(prompts, want);
        assert_eq!(ENROLL_PLACEMENTS, n);
        // 接続 → 削除 → 登録 → READ_ENROLL → READ_DATA ×3。最後の削除はしない
        assert_eq!(port.sent.len(), 7);
        assert_eq!(&port.sent[2][3..10], &[CMD_ENROLL, 0, 12, 17, 0, 0, 0]);
        // 本番の登録はテンプレート ENROLL_TEMPLATES_PRODUCTION 本 (bData[5])、モジュールに渡す撮り直しは ENROLL_RETRIES (bData[10])
        assert_eq!(port.sent[2][6 + 5], ENROLL_TEMPLATES_PRODUCTION);
        assert_eq!(port.sent[2][6 + 10], ENROLL_RETRIES);
        assert_eq!(&port.sent[3][3..10], &[CMD_READ_ENROLL, 0, 4, 17, 0, 0, 0]);
        assert_eq!(port.pauses, Vec::<u32>::new());
    }

    #[test]
    fn enroll_read_failure_after_registering_clears_the_id() {
        let clear_17 = command(CMD_CLEAR_ENROLL, &[17, 0, 0, 0]).to_vec();
        let script = vec![
            connected(),
            cleared(),
            enrolled(),
            Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x0A])),
            cleared_ok(),
        ];
        let (r, port, _) = run_enroll(script, 17);
        assert_eq!(r, Err(VeinError::Rc(0x0A)));
        assert_eq!(port.sent.last(), Some(&clear_17));
        // 削除が送れなくても、返すのは読み出しの失敗 (5 回目の送信 = 削除)
        let script = vec![connected(), cleared(), enrolled(), Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x0A]))];
        let mut port = FailAt(FakePort::new(script), 5);
        assert_eq!(enroll(&mut port, &Timeouts::DEFAULT, 17, ENROLL_TEMPLATES_PRODUCTION, &mut |_| {}), Err(VeinError::Rc(0x0A)));
        assert_eq!(port.0.sent.last(), Some(&clear_17));
    }

    #[test]
    fn enroll_failures_before_registering_do_not_clear_again() {
        let (r, port, _) = run_enroll(vec![None], 17);
        assert_eq!(r, Err(VeinError::NoModule));
        assert_eq!(port.sent.len(), 1);
        let timeout = Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]));
        let (r, port, _) = run_enroll(vec![connected(), cleared(), timeout], 17);
        assert_eq!(r, Err(VeinError::NoFinger));
        assert_eq!(port.sent.len(), 3);
    }

    fn run_identify(script: Vec<Option<Vec<u8>>>) -> (Result<Option<u32>, VeinError>, FakePort) {
        let mut port = FakePort::new(script);
        let r = identify(&mut port, &Timeouts::DEFAULT, &mut |_| {});
        (r, port)
    }

    #[test]
    fn identify_is_verify_zero() {
        let (r, port) = run_identify(vec![connected(), finger(Some(1)), verified(Some(0x0102_0304))]);
        assert_eq!(r, Ok(Some(0x0102_0304)));
        // 接続 → 指の状態 (有る) → 置ききるのを待つ → VERIFY 0
        assert_eq!(port.sent.len(), 3);
        assert_eq!(port.sent[1], command(CMD_FINGER_STATE, &[]).to_vec());
        assert_eq!(port.sent[2], command(CMD_VERIFY, &[0, 0, 0, 0]).to_vec());
        assert_eq!(port.pauses, vec![IDENTIFY_SETTLE_MS]);
        let (r, _) = run_identify(vec![connected(), finger(Some(1)), verified(None)]);
        assert_eq!(r, Ok(None));
        assert_eq!(identify_line(Some(42), None), "VEIN IDENTIFIED 42");
        assert_eq!(identify_line(None, None), "VEIN NOMATCH");
    }

    #[test]
    fn identify_waits_for_the_finger_to_settle() {
        // 無い → 無い → 有る: 問い合わせ間隔で待ち、有るを見てから置ききるのを待つ
        let script = vec![connected(), finger(Some(0)), finger(Some(0)), finger(Some(1)), verified(Some(7))];
        let (r, port) = run_identify(script);
        assert_eq!(r, Ok(Some(7)));
        assert_eq!(port.pauses, vec![SETTLE_POLL_MS, SETTLE_POLL_MS, IDENTIFY_SETTLE_MS]);
        // 非対応・失敗なら待たずに VERIFY (モジュールの指待ちに任せる)
        let unsupported = Some(reply(CMD_FINGER_STATE, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]));
        let (r, port) = run_identify(vec![connected(), unsupported, verified(Some(7))]);
        assert_eq!(r, Ok(Some(7)));
        assert_eq!(port.pauses, Vec::<u32>::new());
        let failed = Some(reply(CMD_FINGER_STATE, &[XG_ERR_FAIL, 0x07]));
        let (r, port) = run_identify(vec![connected(), failed, verified(None)]);
        assert_eq!(r, Ok(None));
        assert_eq!(port.pauses, Vec::<u32>::new());
        // 指が来ないまま上限まで問い合わせたら、そのまま VERIFY
        let t = Timeouts { finger_ms: 2 * SETTLE_POLL_MS, ..Timeouts::DEFAULT };
        let mut port = FakePort::new(vec![connected(), finger(Some(0)), finger(Some(0)), finger(Some(0)), verified(None)]);
        assert_eq!(identify(&mut port, &t, &mut |_| {}), Ok(None));
        assert_eq!(port.pauses, vec![SETTLE_POLL_MS; 3]);
        assert_eq!(port.sent.last(), Some(&command(CMD_VERIFY, &[0, 0, 0, 0]).to_vec()));
        // 包んだポート越しでも同じ順 (置ききるのを待ってから VERIFY)
        let mut port = FailAt(FakePort::new(vec![connected(), finger(Some(1)), verified(Some(7))]), 99);
        assert_eq!(identify(&mut port, &Timeouts::DEFAULT, &mut |_| {}), Ok(Some(7)));
        assert_eq!(port.0.pauses, vec![IDENTIFY_SETTLE_MS]);
    }

    // ---- 照合の点数 (動作記録 GET_DEBUG 0x26) ----

    /// 実機 (2026-10-31、Vein Base) の照合 1 回ぶん: 静脈で一致した塊
    const BLOCK_FV: &str = "CONNECT[1]OK!\r\n0-Gray:127\r\n[0]-Ir:29,40 Gray:105\r\nbH=1760\r\nXG_Create:0,842,125\r\n\
                            PS_GenChar OK:175\r\nMatch.User:15, 0\r\n1:1->A:15, 7,57,67,78,68\r\n\
                            PS_Search OK:FV=15(15),FP=15\r\nUSER:15, th[57, 67, 78], U15, R7, MS:221\r\nCONNECT[1]OK!\r\n";
    /// 同: 指紋互換だけで一致した塊 (`->A:` の行が無い)
    const BLOCK_FP: &str = "CONNECT[1]OK!\n0-Gray:112\nbH=3755\nXG_Create:0,949,125\nPS_GenChar OK:179\n\
                            Match.User:15, 0\nPS_Search OK:FV=0(0),FP=15\nUSER:15, th[0, 0, 0], U0, R0, MS:349\n\0\0\0";
    /// 前の回は静脈で一致、最後の回は指紋互換だけ (起動からの追記)
    const LOG_FV: &str = BLOCK_FV;
    const LOG_FP: &str = BLOCK_FP;

    /// 点数・閾値・経路だけを比べる (規則と層の ID は別の試験で見る)
    fn triple(m: MatchScore) -> (u32, [u32; 3], MatchVia) {
        (m.score, m.th, m.via)
    }

    #[test]
    fn parse_match_log_reads_rules_c_and_e_and_both_layers() {
        // 2026-11-10 実機の塊 (規則 C)。点数は A と同じ位置
        let c = "PS_GenChar OK:1\n1:N->C:11, 6,58,69,75, 62\nIdent3:1287\n2-NO:0\nPS_Search OK:FV=11(11),FP=11\n\
                 USER:11, th[58, 74, 77], U11, R6, MS:1338\n";
        let m = parse_match_log(c, 11).unwrap();
        assert_eq!(triple(m), (62, [58, 74, 77], MatchVia::Fv));
        assert_eq!((m.rule, m.layers, m.fv_score), (Some('C'), Some((11, 11)), None));
        assert_eq!(m.suffix(), " SCORE=62 TH=74 VIA=FV THS=58,74,77 RULE=C FV=11 FP=11");
        // 規則 E: 点数の位置は分からないが静脈で当たった (指紋互換は FAIL)。前は VIA=FP と誤って出していた
        let e = "PS_GenChar OK:1\n###1:USER:10, 132, 61, 56, 78, 15, 8\n1:N->E:10, [64.56.80], 124, 15\nIdent3:1638\n\
                 1-NO:2\nPS_Search FAIL\nUSER:10, th[64, 56, 80], U10, R1, MS:1688\n";
        let m = parse_match_log(e, 10).unwrap();
        assert_eq!(triple(m), (0, [64, 56, 80], MatchVia::Fv));
        assert_eq!((m.rule, m.layers), (Some('E'), None));
        assert_eq!(m.suffix(), " SCORE=0 TH=56 VIA=FV THS=64,56,80 RULE=E");
        // 静脈の層は 10 (77 点)、指紋互換の層は 12 で、モジュールは 12 を返した (取り違えの手がかり)
        let split = "PS_GenChar OK:1\n1:N->A:10, 5,60,62,80,77,1\nIdent3:759\n1-NO:1\nPS_Search OK:FV=10(10),FP=12\n\
                     USER:12, th[60, 62, 80], U10, R5, MS:809\n";
        let m = parse_match_log(split, 12).unwrap();
        assert_eq!(triple(m), (0, [60, 62, 80], MatchVia::Fp));
        assert_eq!((m.rule, m.layers, m.fv_score), (None, Some((10, 12)), Some(77)));
        assert_eq!(m.suffix(), " SCORE=0 TH=62 VIA=FP THS=60,62,80 FV=10 FP=12 FVSCORE=77");
        // 指紋互換だけ (`IDENTT1->:` は静脈の行ではない)
        let fp = "PS_GenChar OK:1\nIDENTT1->:0, 1, 0, 0\nIdent3:727\nPS_Search OK:FV=0(0),FP=10\n\
                  USER:10, th[0, 0, 0], U0, R0, MS:727\n";
        let m = parse_match_log(fp, 10).unwrap();
        assert_eq!(triple(m), (0, [0, 0, 0], MatchVia::Fp));
        assert_eq!((m.rule, m.layers, m.fv_score), (None, Some((0, 10)), None));
        // 不一致の点数も規則 C を拾い、E は飛ばす
        assert_eq!(
            parse_miss_log("PS_GenChar OK\n1:N->C:11, 6,58,69,75, 62\n1:N->E:10, [64.56.80], 124, 15\nPS_Search FAIL\n"),
            Some(MissScore { best: Some(MissBest { id: 11, score: 62, th: [58, 69, 75] }) })
        );
    }

    #[test]
    fn parse_match_log_reads_only_the_last_match_block() {
        assert_eq!(triple(parse_match_log(BLOCK_FV, 15).unwrap()), (68, [57, 67, 78], MatchVia::Fv));
        // 静脈は不一致 (点数 0)、指紋互換で通った。NUL の埋めがあっても読める
        assert_eq!(triple(parse_match_log(BLOCK_FP, 15).unwrap()), (0, [0, 0, 0], MatchVia::Fp));
        // ★ 前の回の `->A:` を拾わない (最後の塊に無ければ 0)
        let log = format!("{BLOCK_FV}{BLOCK_FP}");
        assert_eq!(triple(parse_match_log(&log, 15).unwrap()), (0, [0, 0, 0], MatchVia::Fp));
        let log = format!("{BLOCK_FP}{BLOCK_FV}");
        assert_eq!(parse_match_log(&log, 15).unwrap().score, 68);
        // 1:N は点数の後ろにもう 1 つ付く (実機の塊)。最後のフィールドではなく位置で取る
        let log = "PS_GenChar OK:175\n1:N->A:15, 3,60,71,78,68,1\nPS_Search OK:FV=15(15),FP=15\n\
                   USER:15, th[60, 71, 78], U15, R3, MS:399\n";
        assert_eq!(triple(parse_match_log(log, 15).unwrap()), (68, [60, 71, 78], MatchVia::Fv));
        // 1:N で静脈は外れ、指紋互換で通った塊 (`###1:USER` / `GUESS USER` の行が付く)
        let log = "PS_GenChar OK:175\n###1:USER:15, 97, 57, 55, 72, 3, 0\nGUESS USER:15\n\
                   PS_Search OK:FV=0(15),FP=15\nUSER:15, th[0, 0, 0], U0, R0, MS:906\n";
        assert_eq!(triple(parse_match_log(log, 15).unwrap()), (0, [0, 0, 0], MatchVia::Fp));
        // 1:N (別の ID の行が混じる) は当たった ID の行だけを見る
        let log = "PS_GenChar OK:1\n1:N->A:20, 7,1,2,3,99,1\nUSER:20, th[1, 2, 3]\n\
                   1:N->A:15, 7,50,60,70,58,1\nUSER:15, th[50, 60, 70]\nPS_Search OK:FV=15(15),FP=0\n";
        assert_eq!(triple(parse_match_log(log, 15).unwrap()), (58, [50, 60, 70], MatchVia::Fv));
        // PS_Search の行が無い / 別の ID だけなら、点数と真ん中の閾値で決める
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:7, 7,1,50,9,50\nUSER:7, th[1, 50, 9]\n", 7).unwrap().via, MatchVia::Fv);
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:7, 7,1,50,9,49\nUSER:7, th[1, 50, 9]\n", 7).unwrap().via, MatchVia::Fp);
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:7, 7,1,50,9,60\nUSER:7, th[1, 50, 9]\nPS_Search OK:FV=8,FP=-1\n", 7).unwrap().via, MatchVia::Fv);
        // 応答の付け足し (TH は真ん中)
        assert_eq!(parse_match_log(BLOCK_FV, 15).unwrap().suffix(), " SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15");
    }

    #[test]
    fn parse_match_log_gives_none_when_unreadable() {
        assert_eq!(parse_match_log("", 15), None);
        // 照合の塊が無い (PS_GenChar OK の行が無い)
        assert_eq!(parse_match_log("1:1->A:15, 7,1,2,3,66\nUSER:15, th[1, 2, 3]\n", 15), None);
        // ID が違う (閾値の行が無い)
        assert_eq!(parse_match_log(BLOCK_FV, 16), None);
        // 閾値の行が塊の前にしか無い
        assert_eq!(parse_match_log("USER:15, th[1, 2, 3]\nPS_GenChar OK\n1:1->A:15, 7,1,2,3,5\n", 15), None);
        // 点数が数字でない・コンマの後ろが無い・ID が数字でない行は点数 0 として扱う
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:15, 7,xx\nUSER:15, th[1, 2, 3]\n", 15).unwrap().score, 0);
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:15\nUSER:15, th[1, 2, 3]\n", 15).unwrap().score, 0);
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:x, 7,5\nUSER:15, th[1, 2, 3]\n", 15).unwrap().score, 0);
        // 閾値が 3 つでない・数字でない・閉じていない・th が無い
        for th in ["th[1, 2]", "th[1, 2, 3, 4]", "th[1, 2, x]", "th[1, 2, 3", "x"] {
            let log = format!("PS_GenChar OK\n1:1->A:15, 7,1,2,3,5\nUSER:15, {th}\n");
            assert_eq!(parse_match_log(&log, 15), None, "{th}");
        }
        assert_eq!(parse_match_log("PS_GenChar OK\n1:1->A:15, 7,1,2,3,5\nUSER:x, th[1, 2, 3]\n", 15), None);
    }

    /// GET_DEBUG の応答 (大きさ) と READ_DATA の塊 (512 バイトごと) の台本
    fn debug_script(log: &[u8]) -> Vec<Option<Vec<u8>>> {
        let n = log.len() as u16;
        let mut v = vec![Some(reply(CMD_GET_DEBUG, &[XG_ERR_SUCCESS, n as u8, (n >> 8) as u8]))];
        v.extend(log.chunks(UART_DATA_PACKET_MAX).map(|c| Some(chunk(c))));
        v
    }

    fn with_debug(mut head: Vec<Option<Vec<u8>>>, log: &str) -> Vec<Option<Vec<u8>>> {
        head.extend(debug_script(log.as_bytes()));
        head
    }

    #[test]
    fn identify_and_verify_append_the_score_when_the_log_is_readable() {
        let script = with_debug(vec![connected(), finger(Some(1)), verified(Some(15))], LOG_FV);
        assert_eq!(
            run_t(Command::Identify, script).last().unwrap(),
            "VEIN IDENTIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15"
        );
        let script = with_debug(vec![connected(), finger(Some(1)), verified(Some(15))], LOG_FP);
        assert_eq!(run_t(Command::Verify(15), script).last().unwrap(), "VEIN NOMATCH FPHIT=15 SCORE=0 TH=0 VIA=FP THS=0,0,0 FV=0 FP=15");
        // 4096 バイトまで複数の塊で読む
        let mut big = " ".repeat(DEBUG_LOG_MAX - LOG_FV.len());
        big.push_str(LOG_FV);
        let script = with_debug(vec![connected(), finger(Some(1)), verified(Some(15))], &big);
        assert_eq!(
            run_t(Command::Identify, script).last().unwrap(),
            "VEIN IDENTIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15"
        );
        // 要求は GET_DEBUG (データ無し) → READ_DATA 種別 0x26
        let mut port = FakePort::new(with_debug(vec![connected(), finger(Some(1)), verified(Some(15))], LOG_FV));
        super::run(Command::Identify, &mut None, &mut port, &Timeouts::DEFAULT, &mut |_| {});
        assert_eq!(port.sent[3], command(CMD_GET_DEBUG, &[]).to_vec());
        assert_eq!(port.sent[4], read_data_request(CMD_READ_DATA, CMD_GET_DEBUG, 0, LOG_FV.len() as u32).to_vec());
    }

    #[test]
    fn identify_falls_back_to_the_plain_line_when_the_log_fails() {
        let head = || vec![connected(), finger(Some(1)), verified(Some(15))];
        let plain = vec!["VEIN IDENTIFIED 15"];
        // 返事が無い
        assert_eq!(run_t(Command::Identify, head()), plain);
        // GET_DEBUG が失敗 (非対応) / 大きさが 0・上限超え
        let mut s = head();
        s.push(Some(reply(CMD_GET_DEBUG, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT])));
        assert_eq!(run_t(Command::Identify, s), plain);
        for n in [0u16, DEBUG_LOG_MAX as u16 + 1] {
            let mut s = head();
            s.push(Some(reply(CMD_GET_DEBUG, &[XG_ERR_SUCCESS, n as u8, (n >> 8) as u8])));
            assert_eq!(run_t(Command::Identify, s), plain);
        }
        // 記録が読めない形 / 塊が途中で途切れる
        assert_eq!(run_t(Command::Identify, with_debug(head(), "no match here")), plain);
        let mut s = head();
        s.push(Some(reply(CMD_GET_DEBUG, &[XG_ERR_SUCCESS, 0, 1])));
        s.push(Some(vec![0u8; 10]));
        assert_eq!(run_t(Command::Identify, s), plain);
        // 失敗したら入力を捨てて次の照合に残さない
        let mut port = FakePort::new(head());
        let discards = port.discards;
        let lines = super::run(Command::Identify, &mut None, &mut port, &Timeouts::DEFAULT, &mut |_| {});
        assert_eq!(lines, plain);
        assert_eq!(port.sent.len(), 4);
        assert!(port.discards > discards + 3);
        // 不一致で記録が読めなければ今までの行のまま
        assert_eq!(run_t(Command::Verify(15), vec![connected(), finger(Some(1)), verified(None)]), vec!["VEIN NOMATCH"]);
    }

    /// 実機 (2026-11-01、Vein Station) で落ちた回の点数 (73・80 が閾値 66〜85 をまたいだ) に似せた不一致の塊
    const BLOCK_MISS: &str = "CONNECT[1]OK!\r\n0-Gray:120\r\nXG_Create:0,900,125\r\nPS_GenChar OK:170\r\n\
                              1:N->A:10, 6,61,85,83,80,1\r\n1:N->A:12, 6,50,60,70,41,1\r\nPS_Search FAIL\r\n\0\0";

    #[test]
    fn parse_miss_log_reads_the_best_candidate_of_the_last_block() {
        let best = |id, score, th| Some(MissScore { best: Some(MissBest { id, score, th }) });
        assert_eq!(parse_miss_log(BLOCK_MISS), best(10, 80, [61, 85, 83]));
        // 塊はあるが点数の段階まで進まなかった
        assert_eq!(parse_miss_log("PS_GenChar OK:1\nMatch.User:0, 0\nPS_Search FAIL\n"), Some(MissScore { best: None }));
        // 前の回の `->A:` を拾わない
        assert_eq!(parse_miss_log(&format!("{BLOCK_MISS}PS_GenChar OK:2\nPS_Search FAIL\n")), Some(MissScore { best: None }));
        // 1:1 の形・壊れた行は飛ばす
        assert_eq!(parse_miss_log("PS_GenChar OK\n1:1->A:15, 7,57,67,78,55\n1:1->A:x, 7,1,2,3,99\n1:1->A:16, 7,1,2\n"), best(15, 55, [57, 67, 78]));
        // 塊が無い
        assert_eq!(parse_miss_log(""), None);
        assert_eq!(parse_miss_log("1:N->A:10, 6,61,85,83,80,1\n"), None);
        // 応答の付け足し
        assert_eq!(parse_miss_log(BLOCK_MISS).unwrap().suffix(), " BEST=10 SCORE=80 THS=61,85,83");
        assert_eq!(MissScore { best: None }.suffix(), " SCORE=0");
    }

    #[test]
    fn match_log_line_joins_the_last_block() {
        assert_eq!(
            match_log_line(BLOCK_MISS).unwrap(),
            "VEIN MATCHLOG 1:N->A:10, 6,61,85,83,80,1 | 1:N->A:12, 6,50,60,70,41,1 | PS_Search FAIL"
        );
        assert_eq!(match_log_line("no block"), None);
        // 表示できない文字は落とし、長さを切る
        let long = format!("PS_GenChar OK\n\u{1}{}\n", "x".repeat(1000));
        let line = match_log_line(&long).unwrap();
        assert_eq!(line, format!("VEIN MATCHLOG {}", "x".repeat(MATCH_LOG_LINE_MAX)));
    }

    #[test]
    fn auto_identify_state() {
        let mut a = AutoIdentify::default();
        // OFF の間は指を見ても照合しない
        assert_eq!(a.on_finger(0), None);
        a.set(Some(30), 1_000);
        assert_eq!(a.on_finger(1_000), Some(Command::Identify));
        assert_eq!(a.on_finger(30_999), Some(Command::Identify));
        // 期限ちょうどで切れ、以後は OFF のまま
        assert_eq!(a.on_finger(31_000), None);
        assert_eq!(a, AutoIdentify::default());
        a.set(Some(AUTO_SECS_MAX), 0);
        assert_eq!(a.on_finger(299_999), Some(Command::Identify));
        // ほかの VEIN 命令で OFF
        a.on_other_command();
        assert_eq!(a.on_finger(1), None);
        // OFF 命令
        a.set(Some(5), 0);
        a.set(None, 1);
        assert_eq!(a.on_finger(2), None);
    }

    #[test]
    fn auto_lines() {
        assert_eq!(auto_ok_line(Some(60)), "OK VEIN AUTO ON 60");
        assert_eq!(auto_ok_line(None), "OK VEIN AUTO OFF");
        // run を通っても同じ応答 (スレッドが先に受けるので本来は来ない)
        assert_eq!(run_t(Command::Auto(Some(5)), vec![]), vec!["OK VEIN AUTO ON 5"]);
        assert_eq!(run_t(Command::Auto(None), vec![]), vec!["OK VEIN AUTO OFF"]);
        let hit = || vec![connected(), finger(Some(1)), verified(Some(15))];
        let miss = || vec![connected(), finger(Some(1)), verified(None)];
        let auto = |lines: Vec<String>| lines.iter().map(|l| auto_line(l)).collect::<Vec<_>>();
        let hit_lines = auto(run_t(Command::Identify, with_debug(hit(), LOG_FV)));
        assert_eq!(
            hit_lines,
            vec![
                // 撮影の明るさの行も先頭に出す (外れの回と比べるため)
                "EVT VEIN AUTO CAPLOG 0-Gray:127 | [0]-Ir:29,40 Gray:105 | bH=1760 | XG_Create:0,842,125",
                "EVT VEIN AUTO MATCHLOG Match.User:15, 0 | 1:1->A:15, 7,57,67,78,68 | PS_Search OK:FV=15(15),FP=15 | USER:15, th[57, 67, 78], U15, R7, MS:221 | CONNECT[1]OK!",
                "EVT VEIN AUTO IDENTIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15",
            ]
        );
        let miss_lines = auto(run_t(Command::Identify, with_debug(miss(), BLOCK_MISS)));
        assert_eq!(miss_lines[0], "EVT VEIN AUTO CAPLOG 0-Gray:120 | XG_Create:0,900,125");
        assert_eq!(miss_lines[2], "EVT VEIN AUTO NOMATCH BEST=10 SCORE=80 THS=61,85,83");
        // 指紋互換の層だけの当たりは自動の照合でも不一致 (#861)
        let fp_lines = auto(run_t(Command::Identify, with_debug(hit(), LOG_FP)));
        assert_eq!(fp_lines[2], "EVT VEIN AUTO NOMATCH FPHIT=15 SCORE=0 TH=0 VIA=FP THS=0,0,0 FV=0 FP=15");
        assert_eq!(auto(run_t(Command::Identify, miss())), vec!["EVT VEIN AUTO NOMATCH"]);
        // モジュールが答えない
        let err_lines = auto(run_t(Command::Identify, vec![]));
        assert_eq!(err_lines, vec![format!("EVT VEIN AUTO ERR {}", VeinError::NoModule.reason())]);
        // 画面の arbiter が応答と取り違える部分文字列を含めない
        for l in hit_lines.iter().chain(&miss_lines).chain(&fp_lines).chain(&err_lines) {
            for bad in ["VEIN IDENTIFIED ", "VEIN NOMATCH", "VEIN MATCHLOG", "ERR VEIN"] {
                assert!(!l.contains(bad), "{l:?} に {bad:?}");
            }
        }
        // 先頭が VEIN でない行はそのまま後ろに付ける
        assert_eq!(auto_line("X"), "EVT VEIN AUTO X");
    }

    #[test]
    fn nomatch_and_fp_hits_carry_the_block() {
        let miss = || vec![connected(), finger(Some(1)), verified(None)];
        assert_eq!(
            run_t(Command::Identify, with_debug(miss(), BLOCK_MISS)),
            vec![
                "VEIN CAPLOG 0-Gray:120 | XG_Create:0,900,125",
                "VEIN MATCHLOG 1:N->A:10, 6,61,85,83,80,1 | 1:N->A:12, 6,50,60,70,41,1 | PS_Search FAIL",
                "VEIN NOMATCH BEST=10 SCORE=80 THS=61,85,83",
            ]
        );
        assert_eq!(
            run_t(Command::Verify(15), with_debug(miss(), "PS_GenChar OK:1\nPS_Search FAIL\n")),
            vec!["VEIN MATCHLOG PS_Search FAIL", "VEIN NOMATCH SCORE=0"]
        );
        // 記録に塊が無ければ点数も塊も付けない
        assert_eq!(run_t(Command::Identify, with_debug(miss(), "no block")), vec!["VEIN NOMATCH"]);
        // 指紋互換だけで当たった回は不一致にし (#861)、塊を前に出す
        let hit = || vec![connected(), finger(Some(1)), verified(Some(15))];
        let lines = run_t(Command::Verify(15), with_debug(hit(), LOG_FP));
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "VEIN CAPLOG 0-Gray:112 | bH=3755 | XG_Create:0,949,125");
        assert!(lines[1].starts_with("VEIN MATCHLOG Match.User:15, 0 | PS_Search OK:FV=0(0),FP=15"));
        assert_eq!(lines[2], "VEIN NOMATCH FPHIT=15 SCORE=0 TH=0 VIA=FP THS=0,0,0 FV=0 FP=15");
        // 静脈で普通に当たった回も塊を結果の行の前に 1 行出す (学習の書き込みを後から読むため、#813)
        assert_eq!(
            run_t(Command::Identify, with_debug(hit(), LOG_FV)),
            vec![
                "VEIN CAPLOG 0-Gray:127 | [0]-Ir:29,40 Gray:105 | bH=1760 | XG_Create:0,842,125",
                "VEIN MATCHLOG Match.User:15, 0 | 1:1->A:15, 7,57,67,78,68 | PS_Search OK:FV=15(15),FP=15 | USER:15, th[57, 67, 78], U15, R7, MS:221 | CONNECT[1]OK!",
                "VEIN IDENTIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15",
            ]
        );
        assert_eq!(
            run_t(Command::Verify(15), with_debug(hit(), LOG_FV)),
            vec![
                "VEIN CAPLOG 0-Gray:127 | [0]-Ir:29,40 Gray:105 | bH=1760 | XG_Create:0,842,125",
                "VEIN MATCHLOG Match.User:15, 0 | 1:1->A:15, 7,57,67,78,68 | PS_Search OK:FV=15(15),FP=15 | USER:15, th[57, 67, 78], U15, R7, MS:221 | CONNECT[1]OK!",
                "VEIN VERIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15",
            ]
        );
        // 静脈で当たったが点数の行が読めない塊 (実機 2026-11-02、Vein Base の 1:N) は塊も出す
        let unread = "PS_GenChar OK:1\nIDENTT1->:10, 1, 72, 0\nPS_Search OK:FV=10(10),FP=10\nUSER:10, th[67, 61, 76], U10, R1, MS:200\n";
        assert_eq!(
            run_t(Command::Identify, with_debug(hit(), &unread.replace("10", "15"))),
            vec![
                "VEIN MATCHLOG IDENTT1->:15, 1, 72, 0 | PS_Search OK:FV=15(15),FP=15 | USER:15, th[67, 61, 76], U15, R1, MS:200",
                "VEIN IDENTIFIED 15 SCORE=0 TH=61 VIA=FV THS=67,61,76 FV=15 FP=15",
            ]
        );
        // 記録が読めなければ今までの行のまま (塊も出さない)
        assert_eq!(run_t(Command::Identify, with_debug(hit(), "no block")), vec!["VEIN IDENTIFIED 15"]);
    }

    #[test]
    fn debug_lines_split_clean_and_cut() {
        assert_eq!(debug_lines(""), vec!["VEIN TEST DEBUG END 0"]);
        assert_eq!(
            debug_lines("a b\r\n\n  \nUSER:1, th[1, 2, 3]\0\0\0"),
            vec!["VEIN TEST DEBUG a b", "VEIN TEST DEBUG USER:1, th[1, 2, 3]", "VEIN TEST DEBUG END 2"]
        );
        let long = "あ".repeat(DEBUG_LINE_MAX + 5);
        let l = &debug_lines(&long)[0];
        assert_eq!(l.chars().count(), "VEIN TEST DEBUG ".len() + DEBUG_LINE_MAX);
    }

    #[test]
    fn test_read_connects_then_returns_the_record_lines() {
        let rec: Vec<u8> = (0..700u32).map(|i| i as u8).collect();
        let mut script = vec![connected(), size(rec.len())];
        script.extend(rec.chunks(UART_DATA_PACKET_MAX).map(|c| Some(chunk(c))));
        let mut port = FakePort::new(script);
        let lines = test_read(&mut port, &Timeouts::DEFAULT, 10).unwrap();
        assert_eq!(lines, record_lines(10, &rec));
        assert_eq!(&port.sent[1][3..10], &[CMD_READ_ENROLL, 0, 4, 10, 0, 0, 0]);
        // 接続できない / 未登録 (失敗コード) / 大きさが範囲外
        assert_eq!(test_read(&mut FakePort::new(vec![None]), &Timeouts::DEFAULT, 10), Err(VeinError::NoModule));
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x07]))]);
        assert_eq!(test_read(&mut port, &Timeouts::DEFAULT, 10), Err(VeinError::Rc(0x07)));
        let mut port = FakePort::new(vec![connected(), size(0)]);
        assert_eq!(test_read(&mut port, &Timeouts::DEFAULT, 10), Err(VeinError::ReadFail));
    }

    /// 覚え込みごとの READ_ENROLL の応答 (大きさは `bData[1..5]` の u32 LE)
    fn study_size(n: usize) -> Option<Vec<u8>> {
        let mut d = vec![XG_ERR_SUCCESS];
        d.extend_from_slice(&(n as u32).to_le_bytes());
        Some(reply(CMD_READ_ENROLL, &d))
    }

    #[test]
    fn sync_read_study_sends_len6_with_0x99_and_reads_a_u32_size() {
        // 実機の覚えがある枠の大きさ 16252 (0x3F7C。CHARA_MAX を超えるので素の READ_ENROLL の経路では読めない)
        let rec: Vec<u8> = (0..16252u32).map(|i| (i * 7) as u8).collect();
        let mut script = vec![connected(), study_size(rec.len())];
        script.extend(rec.chunks(UART_DATA_PACKET_MAX).map(|c| Some(chunk(c))));
        let mut port = FakePort::new(script);
        let lines = sync_read_study(&mut port, &Timeouts::DEFAULT, 42).unwrap();
        assert_eq!(lines, record_lines(42, &rec));
        assert_eq!(lines.last().unwrap(), "VEIN RECORD 42 END 16252");
        // READ_ENROLL は len 6: ID (u32 LE) + 0x99 + 0
        assert_eq!(
            &port.sent[1][3..12],
            &[CMD_READ_ENROLL, 0, 6, 42, 0, 0, 0, READ_ENROLL_STUDY, 0]
        );
        // 続く READ_DATA は種別 0x22 で最後まで (32 塊、最後は 16252 - 31 * 512 = 380 バイト)
        assert_eq!(port.sent.len(), 2 + 32);
        assert_eq!(
            port.sent[33],
            read_data_request(CMD_READ_DATA, CMD_READ_ENROLL, 31 * 512, 380).to_vec()
        );
    }

    #[test]
    fn sync_read_study_fails_on_errors_and_sizes_out_of_range() {
        let run = |script: Vec<Option<Vec<u8>>>| {
            sync_read_study(&mut FakePort::new(script), &Timeouts::DEFAULT, 42)
        };
        assert_eq!(run(vec![None]), Err(VeinError::NoModule));
        assert_eq!(
            run(vec![
                connected(),
                Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x07]))
            ]),
            Err(VeinError::Rc(0x07))
        );
        assert_eq!(
            run(vec![connected(), study_size(0)]),
            Err(VeinError::ReadFail)
        );
        // 上限 (0x4000) を超えたら読まずに失敗。CHARA_MAX (書き込み側の上限) より大きい値は通る
        let mut port = FakePort::new(vec![connected(), study_size(STUDY_READ_MAX + 1)]);
        assert_eq!(
            sync_read_study(&mut port, &Timeouts::DEFAULT, 42),
            Err(VeinError::ReadFail)
        );
        assert_eq!(port.sent.len(), 2);
        // bData[3] (u32 の 3 バイト目) が立っていれば 2 バイト読みでは小さく見える値でも上限超え
        let mut d = vec![XG_ERR_SUCCESS];
        d.extend_from_slice(&0x0001_0010u32.to_le_bytes());
        assert_eq!(
            run(vec![connected(), Some(reply(CMD_READ_ENROLL, &d))]),
            Err(VeinError::ReadFail)
        );
    }

    #[test]
    fn run_sync_read_study_returns_record_lines_or_err() {
        let rec = sample_chara(4);
        assert_eq!(
            run_t(
                Command::SyncReadStudy(15),
                vec![connected(), study_size(4), Some(chunk(&rec))]
            ),
            vec![
                "VEIN RECORD 15 0 DEEDDEED".to_string(),
                "VEIN RECORD 15 END 4".to_string()
            ]
        );
        assert_eq!(
            run_t(Command::SyncReadStudy(15), vec![None]),
            vec!["ERR VEIN NO_MODULE"]
        );
    }

    #[test]
    fn test_debug_connects_then_reads_the_log() {
        let mut script = vec![connected()];
        script.extend(debug_script(LOG_FP.as_bytes()));
        let mut port = FakePort::new(script);
        let lines = test_debug(&mut port, &Timeouts::DEFAULT).unwrap();
        assert_eq!(lines[0], "VEIN TEST DEBUG CONNECT[1]OK!");
        assert_eq!(lines.last().unwrap(), "VEIN TEST DEBUG END 8");
        assert_eq!(port.sent[1], command(CMD_GET_DEBUG, &[]).to_vec());
        // 接続できない / 記録が読めない
        assert_eq!(test_debug(&mut FakePort::new(vec![None]), &Timeouts::DEFAULT), Err(VeinError::NoModule));
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_DEBUG, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]))]);
        assert_eq!(test_debug(&mut port, &Timeouts::DEFAULT), Err(VeinError::Rc(XG_ERR_NO_SUPPORT)));
    }

    #[test]
    fn verify_id_is_verify_with_the_id_after_settling() {
        let mut port = FakePort::new(vec![connected(), finger(Some(1)), verified(Some(42))]);
        assert_eq!(verify_id(&mut port, &Timeouts::DEFAULT, 42, &mut |_| {}), Ok(Some(42)));
        assert_eq!(port.sent[2], command(CMD_VERIFY, &[42, 0, 0, 0]).to_vec());
        assert_eq!(port.pauses, vec![IDENTIFY_SETTLE_MS]);
        assert_eq!(verify_line(42, Some(42), None), "VEIN VERIFIED 42");
        assert_eq!(verify_line(42, None, None), "VEIN NOMATCH");
        assert_eq!(sync_info_line(3, 100), "VEIN SYNC INFO USERS=3 MAX=100");
    }

    #[test]
    fn identify_errors() {
        let (r, _) = run_identify(vec![None]);
        assert_eq!(r, Err(VeinError::NoModule));
        let unsupported = Some(reply(CMD_VERIFY, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]));
        assert_eq!(run_identify(vec![connected(), finger(Some(1)), unsupported]).0, Err(VeinError::Unsupported));
        let other = Some(reply(CMD_VERIFY, &[XG_ERR_FAIL, 0x07]));
        assert_eq!(run_identify(vec![connected(), finger(Some(1)), other]).0, Err(VeinError::Rc(0x07)));
        let unknown = Some(reply(CMD_VERIFY, &[0x05]));
        assert_eq!(run_identify(vec![connected(), finger(Some(1)), unknown]).0, Err(VeinError::Rc(0x05)));
        let timeout = Some(reply(CMD_VERIFY, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]));
        assert_eq!(run_identify(vec![connected(), finger(Some(1)), timeout]).0, Err(VeinError::NoFinger));
    }

    #[test]
    fn record_lines_split_by_1024_bytes_and_end_with_the_total() {
        let rec: Vec<u8> = (0..1027u32).map(|i| i as u8).collect();
        let lines = record_lines(17, &rec);
        assert_eq!(lines.len(), 3);
        // "VEIN RECORD 17 0 " (17 文字) + 1024 バイト = 2048 文字
        assert_eq!(lines[0].len(), 17 + 2048);
        assert!(lines[0].starts_with("VEIN RECORD 17 0 000102030405"));
        assert_eq!(lines[1], "VEIN RECORD 17 1024 000102");
        assert_eq!(lines[2], "VEIN RECORD 17 END 1027");
        // 実機の大きさ (8156 バイト) は 8 行 + END。最長の行 (offset 6144) は 21 + 2048 = 2069 文字
        let lines = record_lines(100, &[0xAB; 8156]);
        assert_eq!(lines.len(), 9);
        assert_eq!(lines.iter().map(String::len).max(), Some(2069));
        assert!(lines[7].starts_with("VEIN RECORD 100 7168 ABAB"));
        assert_eq!(lines[8], "VEIN RECORD 100 END 8156");
    }

    /// `slot` を渡して 1 つ処理する。途中経過を受けるクロージャは 1 つにまとめる
    /// (SYNC は途中経過を出さないので、呼び出しごとに書くと呼ばれない関数が残る)
    fn run_in(slot: &mut Option<TemplateAssembler>, cmd: Command, script: Vec<Option<Vec<u8>>>) -> Vec<String> {
        run_on(slot, cmd, &mut FakePort::new(script))
    }

    /// [`run_in`] と同じだが、送った枠を後から見られるよう port を渡す
    fn run_on(slot: &mut Option<TemplateAssembler>, cmd: Command, port: &mut FakePort) -> Vec<String> {
        super::run(cmd, slot, port, &Timeouts::DEFAULT, &mut |_| {})
    }

    fn run_t(cmd: Command, script: Vec<Option<Vec<u8>>>) -> Vec<String> {
        run_in(&mut None, cmd, script)
    }

    /// GET_SYSTEM_INFO の応答 (重複登録の検査 `dup`)
    fn sysinfo(dup: u8) -> Option<Vec<u8>> {
        let mut d = [0u8; DATA_LEN];
        d[SYSINFO_DUP_CHECK_AT] = dup;
        Some(reply(CMD_GET_SYSTEM_INFO, &d))
    }

    fn set_dup_ok() -> Option<Vec<u8>> {
        Some(reply(CMD_SET_DUP_CHECK, &[XG_ERR_SUCCESS]))
    }

    /// `VEIN IDENTIFY KEEP` の台本: 接続 → 設定を読む → 重複を切る → 作業用 ID を消す → 1 本撮る → 読む → 消す →
    /// 照合 (`verify`) → 重複を戻す
    fn keep_script(data: &[u8], verify: Option<Vec<u8>>) -> Vec<Option<Vec<u8>>> {
        vec![
            connected(),
            sysinfo(1),
            set_dup_ok(),
            cleared(),
            enrolled(),
            size(data.len()),
            Some(chunk(data)),
            cleared_ok(),
            verify,
            set_dup_ok(),
        ]
    }

    #[test]
    fn identify_keep_captures_then_identifies_without_letting_go_and_restores_the_dup_check() {
        let data = sample_chara(4);
        let mut port = FakePort::new(keep_script(&data, verified(Some(15))));
        let mut prompts = Vec::new();
        let got = capture_identify(&mut port, &Timeouts::DEFAULT, &mut |p| prompts.push(p));
        assert_eq!(got, Ok((data.clone(), Some(15), None)));
        // 送った順: 接続 → 設定を読む → 重複を切る (0) → 作業用 ID 1 を消す → 1 本撮る → 読む ×2 → 作業用 ID を消す →
        // 1:N 照合 (ID 0) → 重複を元 (1) に戻す → 動作記録を読む (読めなければ今までどおり当たり)
        let cmds: Vec<u8> = port.sent.iter().map(|p| p[3]).collect();
        assert_eq!(
            cmds,
            vec![
                CMD_CONNECTION,
                CMD_GET_SYSTEM_INFO,
                CMD_SET_DUP_CHECK,
                CMD_CLEAR_ENROLL,
                CMD_ENROLL,
                CMD_READ_ENROLL,
                CMD_READ_DATA,
                CMD_CLEAR_ENROLL,
                CMD_VERIFY,
                CMD_SET_DUP_CHECK,
                CMD_GET_DEBUG
            ]
        );
        assert_eq!(port.sent[2], command(CMD_SET_DUP_CHECK, &[0]).to_vec());
        assert_eq!(&port.sent[4][6..11], &[1, 0, 0, 0, 0]);
        assert_eq!(port.sent[4][6 + 5], 1);
        assert_eq!(port.sent[7], command(CMD_CLEAR_ENROLL, &SCRATCH_ID.to_le_bytes()).to_vec());
        assert_eq!(&port.sent[8][6..10], &[0, 0, 0, 0]);
        assert_eq!(port.sent[9], command(CMD_SET_DUP_CHECK, &[1]).to_vec());
        // 途中の「離して」は渡さず、当たった最後に 1 回だけ
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Place, Prompt::Release]);
    }

    #[test]
    fn identify_keep_miss_does_not_say_release_and_skips_the_dup_toggle_when_it_is_off() {
        let data = sample_chara(4);
        // 重複登録の検査が元から切れていれば、切りも戻しもしない
        let script = vec![connected(), sysinfo(0), cleared(), enrolled(), size(4), Some(chunk(&data)), cleared_ok(), verified(None)];
        let mut port = FakePort::new(script);
        let mut prompts = Vec::new();
        let got = capture_identify(&mut port, &Timeouts::DEFAULT, &mut |p| prompts.push(p));
        assert_eq!(got, Ok((data, None, None)));
        assert!(port.sent.iter().all(|p| p[3] != CMD_SET_DUP_CHECK));
        assert!(!prompts.contains(&Prompt::Release));
    }

    /// 途中経過を捨てて `VEIN IDENTIFY KEEP` の本体を回す (失敗の試験は途中経過が来る前に止まるものが多いので 1 つにまとめる)
    fn keep(port: &mut FakePort) -> Result<KeepCapture, VeinError> {
        capture_identify(port, &Timeouts::DEFAULT, &mut |_| {})
    }

    #[test]
    fn identify_keep_restores_the_dup_check_and_clears_the_scratch_id_on_failure() {
        // 読み出しに失敗: 作業用 ID は消し、照合はせず、重複は戻す
        let script = vec![
            connected(),
            sysinfo(1),
            set_dup_ok(),
            cleared(),
            enrolled(),
            Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x0A])),
            cleared_ok(),
            set_dup_ok(),
        ];
        let mut port = FakePort::new(script);
        let got = keep(&mut port);
        assert_eq!(got, Err(VeinError::Rc(0x0A)));
        let cmds: Vec<u8> = port.sent.iter().map(|p| p[3]).collect();
        assert_eq!(cmds.last(), Some(&CMD_SET_DUP_CHECK));
        assert!(!cmds.contains(&CMD_VERIFY));
        assert_eq!(port.sent[6], command(CMD_CLEAR_ENROLL, &SCRATCH_ID.to_le_bytes()).to_vec());
        // 撮影 (指待ちの時間切れ) で失敗しても戻す
        let script = vec![connected(), sysinfo(1), set_dup_ok(), cleared(), Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT])), set_dup_ok()];
        let mut port = FakePort::new(script);
        assert!(keep(&mut port).is_err());
        assert_eq!(port.sent.last().unwrap(), &command(CMD_SET_DUP_CHECK, &[1]).to_vec());
        // 設定を読めない・重複を切れないときは撮らない
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]))]);
        assert_eq!(keep(&mut port), Err(VeinError::Unsupported));
        let mut port = FakePort::new(vec![connected(), sysinfo(1), Some(reply(CMD_SET_DUP_CHECK, &[XG_ERR_FAIL, 0x05]))]);
        assert_eq!(keep(&mut port), Err(VeinError::Rc(0x05)));
        assert!(port.sent.iter().all(|p| p[3] != CMD_ENROLL));
    }

    /// 実機 (2026-11-05、開発用の Vein Station) の KEEP の外れの動作記録を縮めたもの: 前の回の撮影 → 重複を切る →
    /// 作業用 ID に 1 本撮る → 照合 (点数の段階まで進まない) → 重複を戻す
    const LOG_KEEP_MISS: &str = "[0]-Ir:29,40 Gray:118\nSet DuCheck:0\nUserId 1, Times 1, ReTryTimes 2\n1-CHECK FINGER, gray = 25, 1\n\
        2-IrBright:26, 40\n[0]-Ir:26,40 Gray:97\nXG_Create:0,886,127\nPS_GenChar OK:171\nWriteEnroll:0,1,0\nPS_GenChar OK\n\
        &&&lineW:9\n&&&lineW:10\nIDENTT1->:0, 1, 0, 0\nIdent3:265\nPS_Search FAIL\nUSER:0, th[0, 0, 0], U0, R0, MS:265\nSet DuCheck:1\n";

    /// 登録 (ID 19 に 1 本) の動作記録を縮めたもの: 前の回 → 19 を撮り始める → 静脈が写らず撮り直し → 撮れた
    const LOG_ENROLL: &str = "[0]-Ir:29,40 Gray:118\nUserId 19, Times 1, ReTryTimes 3\n1-CHECK FINGER, gray = 26, 1\n\
        2-IrBright:18, 10\n[0]-Ir:18,10 Gray:21\nPS_GenChar OK\n0-Gray:59\n2-IrBright:56, 40\n[0]-Ir:56,40 Gray:78\n\
        XG_Create:0,1126,124\nWriteEnroll:19,1,0\n";

    #[test]
    fn caplog_keeps_the_lines_that_were_never_logged() {
        let log = "UserId 19, Times 1\nRECV PACKET TIMEOUT:Len 1\n0-Gray:20\n[0]-Ir:99,40 Gray:21\nerror!#3\n\
                   WaitFinger timeout:0,1\n0-Gray:61\n[0]-Ir:61,40 Gray:49\n++Expose: 1142\n[1]-Ir:99,40 Gray:59\nbL=2\n\
                   bH=1760\nXG_Create:0,1046,127\nWriteEnroll:19,1,0\n";
        assert_eq!(
            enroll_capture_log_line(log, 19).unwrap(),
            "VEIN CAPLOG RECV PACKET TIMEOUT:Len 1 | 0-Gray:20 | [0]-Ir:99,40 Gray:21 | error!#3 | WaitFinger timeout:0,1 | \
             0-Gray:61 | [0]-Ir:61,40 Gray:49 | ++Expose: 1142 | [1]-Ir:99,40 Gray:59 | bL=2 | bH=1760 | XG_Create:0,1046,127"
        );
    }

    #[test]
    fn caplog_keeps_the_expose_lines() {
        let log = "CONNECT[1]OK!\nUSER:10, th[77, 79, 82], U10, R0, MS:274\n0-Gray:36\n2-IrBright:74, 40\n\
                   [0]-Ir:74,40 Gray:44\n++Expose: 1172\n[1]-Ir:99,40 Gray:38\n++Expose: 1484\n[2]-Ir:99,40 Gray:62\n\
                   XG_Create:0,907,126\nPS_GenChar OK:173\n1:N->A:10, 0,66,83,81,64,1\n";
        assert_eq!(
            verify_capture_log_line(log).unwrap(),
            "VEIN CAPLOG 0-Gray:36 | 2-IrBright:74, 40 | [0]-Ir:74,40 Gray:44 | ++Expose: 1172 | \
             [1]-Ir:99,40 Gray:38 | ++Expose: 1484 | [2]-Ir:99,40 Gray:62 | XG_Create:0,907,126"
        );
    }

    #[test]
    fn enroll_capture_log_line_keeps_the_lines_after_the_id_started() {
        assert_eq!(
            enroll_capture_log_line(LOG_ENROLL, 19).unwrap(),
            "VEIN CAPLOG 1-CHECK FINGER, gray = 26, 1 | 2-IrBright:18, 10 | [0]-Ir:18,10 Gray:21 | 0-Gray:59 | \
             2-IrBright:56, 40 | [0]-Ir:56,40 Gray:78 | XG_Create:0,1126,124"
        );
        // 別の ID の印・撮影の行が無ければ出さない
        assert_eq!(enroll_capture_log_line(LOG_ENROLL, 1), None);
        assert_eq!(enroll_capture_log_line("UserId 19, Times 1\nWriteEnroll:19,1,0\n", 19), None);
        // 長いときは後ろ (最後の撮影) を残す
        let long = format!("UserId 19, Times 1\n{}[0]-Ir:56,40 Gray:78\n", "[0]-Ir:9,10 Gray:9\n".repeat(100));
        let line = enroll_capture_log_line(&long, 19).unwrap();
        assert_eq!(line.len(), "VEIN CAPLOG ".len() + MATCH_LOG_LINE_MAX);
        assert!(line.ends_with("[0]-Ir:56,40 Gray:78"));
    }

    #[test]
    fn enroll_emits_the_caplog_before_the_record_and_the_error() {
        let data = sample_chara(4);
        let ok = with_debug(vec![connected(), cleared(), enrolled(), size(4), Some(chunk(&data))], LOG_ENROLL);
        let lines = run_t(Command::Enroll(19, 1), ok);
        assert!(lines[0].starts_with("VEIN CAPLOG 1-CHECK FINGER"));
        assert_eq!(lines[1..], ["VEIN RECORD 19 0 DEEDDEED".to_string(), "VEIN RECORD 19 END 4".to_string()]);
        let miss = with_debug(vec![connected(), cleared(), Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]))], LOG_ENROLL);
        let lines = run_t(Command::Enroll(19, 1), miss);
        assert!(lines[0].ends_with("[0]-Ir:56,40 Gray:78 | XG_Create:0,1126,124"));
        assert_eq!(lines[1], "ERR VEIN NO_FINGER");
        // モジュールが居ない回は動作記録を読まない
        let mut port = FakePort::new(vec![None]);
        let lines = run_on(&mut None, Command::Enroll(19, 1), &mut port);
        assert_eq!(lines, vec!["ERR VEIN NO_MODULE"]);
        assert_eq!(port.sent.len(), 1);
    }

    #[test]
    fn capture_log_line_keeps_the_capture_lines_of_the_last_keep() {
        assert_eq!(
            capture_log_line(LOG_KEEP_MISS).unwrap(),
            "VEIN CAPLOG 1-CHECK FINGER, gray = 25, 1 | 2-IrBright:26, 40 | [0]-Ir:26,40 Gray:97 | XG_Create:0,886,127 | \
             &&&lineW:9 | &&&lineW:10"
        );
        // 重複を切らなかった回は作業用 ID を撮り始めた行から
        let off = LOG_KEEP_MISS.replace("Set DuCheck:0\n", "");
        assert_eq!(capture_log_line(&off), capture_log_line(LOG_KEEP_MISS));
        // 印も撮影の行も無ければ出さない
        assert_eq!(capture_log_line("[0]-Ir:29,40 Gray:118\n"), None);
        assert_eq!(capture_log_line("Set DuCheck:0\nPS_Search FAIL\n"), None);
        // 表示できない文字は落とし、長さを切る
        let long = format!("Set DuCheck:0\n\u{1}Gray:{}\n", "9".repeat(1000));
        assert_eq!(capture_log_line(&long).unwrap().len(), "VEIN CAPLOG ".len() + MATCH_LOG_LINE_MAX);
    }

    /// `VEIN IDENTIFY KEEP LATE` を回し、出した行・途中経過・送った命令の種類を返す
    fn late(script: Vec<Option<Vec<u8>>>) -> (Vec<String>, Vec<Prompt>, Vec<u8>) {
        let mut port = FakePort::new(script);
        let (mut lines, mut prompts) = (Vec::new(), Vec::new());
        identify_keep_late(&mut port, &Timeouts::DEFAULT, &mut |p| prompts.push(p), &mut |l| lines.push(l));
        (lines, prompts, port.sent.iter().map(|p| p[3]).collect())
    }

    /// 照合まで (接続 → 指を待つ → 設定を読む → 重複を切る → 照合) の台本
    fn late_head(dup: u8, verify: Option<Vec<u8>>) -> Vec<Option<Vec<u8>>> {
        let mut v = vec![connected(), finger(Some(1)), sysinfo(dup)];
        if dup != 0 {
            v.push(set_dup_ok());
        }
        v.push(verify);
        v
    }

    #[test]
    fn identify_keep_late_emits_the_result_before_capturing_the_record() {
        let data = sample_chara(4);
        let mut script = with_debug(late_head(1, verified(Some(15))), LOG_FV);
        script.extend([finger(Some(1)), cleared(), enrolled(), size(4), Some(chunk(&data)), cleared_ok(), set_dup_ok()]);
        let (lines, prompts, cmds) = late(script);
        assert_eq!(
            lines,
            vec![
                "VEIN CAPLOG 0-Gray:127 | [0]-Ir:29,40 Gray:105 | bH=1760 | XG_Create:0,842,125",
                "VEIN MATCHLOG Match.User:15, 0 | 1:1->A:15, 7,57,67,78,68 | PS_Search OK:FV=15(15),FP=15 | USER:15, th[57, 67, 78], U15, R7, MS:221 | CONNECT[1]OK!",
                "VEIN IDENTIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15",
                "VEIN RECORD 1 0 DEEDDEED",
                "VEIN RECORD 1 END 4",
                "VEIN KEEP DONE",
            ]
        );
        // 照合の「離して」と撮影の途中経過は渡さず、撮れた合図で 1 回だけ
        assert_eq!(prompts, vec![Prompt::Place, Prompt::Release]);
        // 照合 → 動作記録 → 指を見る → 作業用 ID に撮る → 読む → 消す → 重複を戻す
        let at = cmds.iter().position(|&c| c == CMD_VERIFY).unwrap();
        assert_eq!(
            cmds[at..].iter().copied().filter(|&c| c != CMD_READ_DATA).collect::<Vec<_>>(),
            vec![CMD_VERIFY, CMD_GET_DEBUG, CMD_FINGER_STATE, CMD_CLEAR_ENROLL, CMD_ENROLL, CMD_READ_ENROLL, CMD_CLEAR_ENROLL, CMD_SET_DUP_CHECK]
        );
        assert_eq!(cmds[..at], [CMD_CONNECTION, CMD_FINGER_STATE, CMD_GET_SYSTEM_INFO, CMD_SET_DUP_CHECK]);
    }

    #[test]
    fn identify_keep_late_miss_does_not_capture_and_restores_the_dup_check() {
        let mut script = late_head(1, verified(None));
        script.extend([None, set_dup_ok()]);
        let (lines, prompts, cmds) = late(script);
        assert_eq!(lines, vec!["VEIN NOMATCH"]);
        assert!(!prompts.contains(&Prompt::Release));
        assert_eq!(cmds.last(), Some(&CMD_SET_DUP_CHECK));
        assert!(!cmds.contains(&CMD_ENROLL));
    }

    #[test]
    fn identify_keep_late_errors_end_with_the_err_line_and_restore_the_dup_check() {
        assert_eq!(late(vec![None]).0, vec!["ERR VEIN NO_MODULE"]);
        let mut script = late_head(1, None);
        script.push(set_dup_ok());
        let (lines, _, cmds) = late(script);
        assert_eq!(lines, vec!["ERR VEIN TIMEOUT"]);
        assert_eq!(&cmds[cmds.len() - 2..], &[CMD_VERIFY, CMD_SET_DUP_CHECK]);
        // 重複が元から切れていれば戻さない
        let (lines, _, cmds) = late(late_head(0, None));
        assert_eq!(lines, vec!["ERR VEIN TIMEOUT"]);
        assert!(!cmds.contains(&CMD_SET_DUP_CHECK));
    }

    #[test]
    fn identify_keep_late_skips_the_capture_when_the_finger_is_gone_or_the_capture_fails() {
        // 指が離れていた: 撮らずに SKIP (「離して」は鳴らす)
        let mut script = late_head(0, verified(Some(15)));
        script.extend([None, finger(Some(0))]);
        let (lines, prompts, cmds) = late(script);
        assert_eq!(lines, vec!["VEIN IDENTIFIED 15", "VEIN KEEP SKIP NO_FINGER"]);
        assert_eq!(prompts.last(), Some(&Prompt::Release));
        assert!(!cmds.contains(&CMD_ENROLL));
        // 指の問い合わせが返らない
        let mut script = late_head(0, verified(Some(15)));
        script.extend([None, None]);
        assert_eq!(late(script).0[1], format!("VEIN KEEP SKIP {}", VeinError::Timeout.reason()));
        // 指の問い合わせが非対応なら撮ってみる。撮影が失敗したら作業用 ID を消して SKIP
        let mut script = late_head(0, verified(Some(15)));
        script.extend([None, Some(reply(CMD_FINGER_STATE, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT])), cleared(), None, cleared_ok()]);
        let (lines, _, cmds) = late(script);
        assert_eq!(lines[1], "VEIN KEEP SKIP TIMEOUT");
        assert_eq!(&cmds[cmds.len() - 2..], &[CMD_ENROLL, CMD_CLEAR_ENROLL]);
    }

    #[test]
    fn identify_keep_late_releases_before_reading_the_record() {
        let data = sample_chara(4);
        let mut script = late_head(0, verified(Some(15)));
        script.extend([None, finger(Some(1)), cleared(), enrolled(), size(4), Some(chunk(&data)), cleared_ok()]);
        let mut port = FakePort::new(script);
        let sends = port.sends.clone();
        let (mut lines, mut at_release) = (Vec::new(), Vec::new());
        identify_keep_late(
            &mut port,
            &Timeouts::DEFAULT,
            &mut |p| {
                if p == Prompt::Release {
                    at_release.push(sends.get())
                }
            },
            &mut |l| lines.push(l),
        );
        assert_eq!(lines.last().map(String::as_str), Some("VEIN KEEP DONE"));
        // 「離して」は ENROLL の途中 (最後に送ったのが ENROLL) の 1 回だけで、READ_ENROLL はその後ろ
        assert_eq!(at_release.len(), 1);
        let cmds: Vec<u8> = port.sent.iter().map(|p| p[3]).collect();
        assert_eq!(cmds[at_release[0] - 1], CMD_ENROLL);
        let read = cmds.iter().position(|&c| c == CMD_READ_ENROLL).unwrap();
        assert!(read >= at_release[0]);
    }

    #[test]
    fn identify_keep_late_does_not_release_twice_when_the_capture_fails_after_release() {
        let mut failed = reply(CMD_ENROLL, &[XG_INPUT_FINGER]);
        failed.extend(reply(CMD_ENROLL, &[XG_RELEASE_FINGER]));
        failed.extend(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_VERIFY]));
        let mut script = late_head(1, verified(Some(15)));
        script.extend([None, finger(Some(1)), cleared(), Some(failed), cleared_ok(), set_dup_ok()]);
        let (lines, prompts, cmds) = late(script);
        assert_eq!(lines.last().unwrap(), &format!("VEIN KEEP SKIP {}", VeinError::Rc(XG_ERR_VERIFY).reason()));
        assert_eq!(prompts.iter().filter(|&&p| p == Prompt::Release).count(), 1);
        assert!(!cmds.contains(&CMD_READ_ENROLL));
        assert_eq!(&cmds[cmds.len() - 2..], &[CMD_CLEAR_ENROLL, CMD_SET_DUP_CHECK]);
    }

    #[test]
    fn run_and_run_each_handle_identify_keep_late() {
        let mut script = late_head(0, verified(None));
        script.push(None);
        assert_eq!(run_t(Command::IdentifyKeepLate, script.clone()), vec!["VEIN NOMATCH"]);
        let mut lines = Vec::new();
        let mut quiet = |_: Prompt| {};
        let mut port = FakePort::new(script);
        run_each(Command::IdentifyKeepLate, &mut None, &mut port, &Timeouts::DEFAULT, &mut quiet, &mut |l| lines.push(l));
        assert_eq!(lines, vec!["VEIN NOMATCH"]);
        // ほかの口は run の行をそのまま
        let mut lines = Vec::new();
        run_each(Command::SyncInfo, &mut None, &mut FakePort::new(vec![None]), &Timeouts::DEFAULT, &mut quiet, &mut |l| lines.push(l));
        assert_eq!(lines, vec!["ERR VEIN NO_MODULE"]);
    }

    /// 2026-12-12 測定台の実記録: 前の照合の塊 → 書き戻しの失敗 → 暗い撮影の失敗 (`PS_GenChar OK` を書かず、
    /// 指紋互換の `PS_Search OK:FP=10` だけ)。#390
    const LOG_FAILED_CAPTURE: &str = concat!(
        "XG_Create:0,1189,126\r\n",
        "PS_GenChar OK:176\r\n",
        "posEnd:9\r\n",
        "1:N->A:10, 0,77,64,79,61,2\r\n",
        "Ident3:189\r\n",
        "time: 2,6,6\r\n",
        "1-NO:2\r\n",
        "PS_Search OK:FV=10(10),FP=10\r\n",
        "USER:10, th[77, 64, 79], U10, R0, MS:239\r\n",
        "CONNECT[1]OK!\r\n",
        "U:10,16252 Size 16220, Encode 1, 0x2000E188\r\n",
        "AES:checksum 0x21C6, 0x1F68\r\n",
        "ret = 3\r\n",
        "CONNECT[1]OK!\r\n",
        "CONNECT[1]OK!\r\n",
        "0-Gray:167\r\n",
        "2-IrBright:26, 40\r\n",
        "[0]-Ir:26,40 Gray:10\r\n",
        "[1]-Ir:55,40 Gray:15\r\n",
        "++Expose: 1090\r\n",
        "[2]-Ir:99,40 Gray:11\r\n",
        "++Expose: 1564\r\n",
        "[3]-Ir:99,40 Gray:11\r\n",
        "error!#3\r\n",
        "PS_Search OK:FP=10\r\n",
        "CONNECT[1]OK!\r\n",
    );

    #[test]
    fn a_failed_capture_after_the_last_match_does_not_reuse_the_previous_block() {
        assert_eq!(parse_match_log(LOG_FAILED_CAPTURE, 10), None);
        assert_eq!(parse_miss_log(LOG_FAILED_CAPTURE), None);
        assert_eq!(match_log_line(LOG_FAILED_CAPTURE), None);
        assert_eq!(
            verify_capture_log_line(LOG_FAILED_CAPTURE).unwrap(),
            "VEIN CAPLOG 0-Gray:167 | 2-IrBright:26, 40 | [0]-Ir:26,40 Gray:10 | [1]-Ir:55,40 Gray:15 | ++Expose: 1090 | [2]-Ir:99,40 Gray:11 | ++Expose: 1564 | [3]-Ir:99,40 Gray:11 | error!#3"
        );
    }

    #[test]
    fn the_previous_match_is_still_read_when_the_log_ends_with_it() {
        let before = &LOG_FAILED_CAPTURE[..LOG_FAILED_CAPTURE.find("0-Gray:167").unwrap()];
        let m = parse_match_log(before, 10).unwrap();
        assert_eq!(m.score, 61);
        assert_eq!(m.th, [77, 64, 79]);
    }

    #[test]
    fn the_failed_capture_caplog_starts_at_its_first_capture_line() {
        let log = "PS_GenChar OK\nUSER:1, th[1, 2, 3]\n0-Gray:20\nerror!#3\n0-Gray:61\nerror!#3\n";
        assert_eq!(verify_capture_log_line(log).unwrap(), "VEIN CAPLOG 0-Gray:20 | error!#3 | 0-Gray:61 | error!#3");
    }

    #[test]
    fn verify_capture_log_line_takes_the_capture_lines_before_the_last_match() {
        assert_eq!(
            verify_capture_log_line(BLOCK_FV).unwrap(),
            "VEIN CAPLOG 0-Gray:127 | [0]-Ir:29,40 Gray:105 | bH=1760 | XG_Create:0,842,125"
        );
        // 前の照合の終わりから・重複を切った行から
        let two = format!("{BLOCK_FV}Set DuCheck:0\n0-Gray:61\nPS_GenChar OK\nPS_Search FAIL\n");
        assert_eq!(verify_capture_log_line(&two).unwrap(), "VEIN CAPLOG 0-Gray:61");
        // 照合の塊が無い・区切りが無い・撮影の行が無い
        assert_eq!(verify_capture_log_line("0-Gray:1\n"), None);
        assert_eq!(verify_capture_log_line("0-Gray:1\nPS_GenChar OK\n"), None);
        assert_eq!(verify_capture_log_line("MS:1\nposEnd:9\nPS_GenChar OK\n"), None);
    }

    #[test]
    fn identify_keep_puts_the_capture_line_first_on_a_hit_and_a_miss() {
        let data = sample_chara(4);
        let lines = run_t(Command::IdentifyKeep, with_debug(keep_script(&data, verified(None)), LOG_KEEP_MISS));
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("VEIN CAPLOG 1-CHECK FINGER"));
        assert!(lines[1].starts_with("VEIN MATCHLOG &&&lineW:9"));
        assert_eq!(lines[2], "VEIN NOMATCH SCORE=0");
        let lines = run_t(Command::IdentifyKeep, with_debug(keep_script(&data, verified(Some(15))), LOG_KEEP_MISS));
        assert!(lines[0].starts_with("VEIN CAPLOG "));
        assert_eq!(lines[1], "VEIN RECORD 1 0 DEEDDEED");
    }

    #[test]
    fn identify_keep_lines_carry_the_record_only_on_a_hit() {
        let data = sample_chara(4);
        assert_eq!(
            run_t(Command::IdentifyKeep, keep_script(&data, verified(Some(15)))),
            vec!["VEIN RECORD 1 0 DEEDDEED", "VEIN RECORD 1 END 4", "VEIN IDENTIFIED 15"]
        );
        assert_eq!(run_t(Command::IdentifyKeep, keep_script(&data, verified(None))), vec!["VEIN NOMATCH"]);
        assert_eq!(
            run_t(Command::IdentifyKeepAll, keep_script(&data, verified(None))),
            vec!["VEIN RECORD 1 0 DEEDDEED", "VEIN RECORD 1 END 4", "VEIN NOMATCH"]
        );
        assert_eq!(run_t(Command::IdentifyKeep, vec![connected(), Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]))]), vec!["ERR VEIN UNSUPPORTED"]);
    }

    /// `cmd` を回し、出した行と途中経過を返す
    fn run_p(cmd: Command, script: Vec<Option<Vec<u8>>>) -> (Vec<String>, Vec<Prompt>) {
        let mut prompts = Vec::new();
        let lines = super::run(cmd, &mut None, &mut FakePort::new(script), &Timeouts::DEFAULT, &mut |p| prompts.push(p));
        (lines, prompts)
    }

    #[test]
    fn fp_only_hits_are_nomatch_without_release_on_every_path() {
        const FP: &str = "VEIN NOMATCH FPHIT=15 SCORE=0 TH=0 VIA=FP THS=0,0,0 FV=0 FP=15";
        let matchlog = match_log_line(LOG_FP).unwrap();
        let caplog = verify_capture_log_line(LOG_FP).unwrap();
        let hit = || vec![connected(), finger(Some(1)), verified(Some(15))];
        // 素の IDENTIFY / VERIFY (VEIN AUTO もこの経路)。「離して」はモジュールの VERIFY の途中経過で当たり外れに
        // 関係なく出るので、途中経過は外れた回と同じ
        let miss = || vec![connected(), finger(Some(1)), verified(None)];
        for cmd in [Command::Identify, Command::Verify(15)] {
            let name = format!("{cmd:?}");
            let (_, missed) = run_p(cmd.clone(), miss());
            let (lines, prompts) = run_p(cmd, with_debug(hit(), LOG_FP));
            assert_eq!(lines, vec![caplog.clone(), matchlog.clone(), FP.to_string()], "{name}");
            assert_eq!(prompts, missed, "{name}");
        }
        // KEEP: 記録を出さず、「離して」も渡さない
        let data = sample_chara(4);
        let (lines, prompts) = run_p(Command::IdentifyKeep, with_debug(keep_script(&data, verified(Some(15))), LOG_FP));
        assert_eq!(lines, vec![matchlog.clone(), FP.to_string()]);
        assert!(!prompts.contains(&Prompt::Release));
        // KEEP ALL: 外れの回と同じく記録は出す
        let (lines, prompts) = run_p(Command::IdentifyKeepAll, with_debug(keep_script(&data, verified(Some(15))), LOG_FP));
        assert_eq!(lines, vec!["VEIN RECORD 1 0 DEEDDEED".to_string(), "VEIN RECORD 1 END 4".into(), matchlog.clone(), FP.into()]);
        assert!(!prompts.contains(&Prompt::Release));
        // KEEP LATE: 結果の行で打ち切り、後ろの撮影をせず重複を戻す
        let mut script = with_debug(late_head(1, verified(Some(15))), LOG_FP);
        script.push(set_dup_ok());
        let (lines, prompts, cmds) = late(script);
        assert_eq!(&lines[lines.len() - 2..], &[matchlog, FP.to_string()]);
        assert!(!prompts.contains(&Prompt::Release));
        assert!(!cmds.contains(&CMD_ENROLL));
        assert_eq!(cmds.last(), Some(&CMD_SET_DUP_CHECK));
    }

    #[test]
    fn fv_hits_and_unreadable_logs_stay_hits() {
        let data = sample_chara(4);
        // 静脈で当たった KEEP は記録を出して「離して」を渡す
        let (lines, prompts) = run_p(Command::IdentifyKeep, with_debug(keep_script(&data, verified(Some(15))), LOG_FV));
        assert_eq!(lines[0], "VEIN RECORD 1 0 DEEDDEED");
        assert_eq!(lines.last().unwrap(), "VEIN IDENTIFIED 15 SCORE=68 TH=67 VIA=FV THS=57,67,78 RULE=A FV=15 FP=15");
        assert_eq!(prompts.last(), Some(&Prompt::Release));
        // 記録に塊が無い (経路が分からない) 回は今までどおり当たり
        let (lines, prompts) = run_p(Command::IdentifyKeep, with_debug(keep_script(&data, verified(Some(15))), "no block"));
        assert_eq!(lines, vec!["VEIN RECORD 1 0 DEEDDEED", "VEIN RECORD 1 END 4", "VEIN IDENTIFIED 15"]);
        assert_eq!(prompts.last(), Some(&Prompt::Release));
        let hit = || vec![connected(), finger(Some(1)), verified(Some(15))];
        assert_eq!(run_t(Command::Verify(15), with_debug(hit(), "no block")), vec!["VEIN VERIFIED 15"]);
        assert_eq!(fp_hit(None, Some(LOG_FP)), None);
        assert_eq!(fp_hit(Some(15), None), None);
        assert_eq!(accepted_hit(Some(15), Some(LOG_FV)), Some(15));
        assert_eq!(accepted_hit(Some(15), Some(LOG_FP)), None);
    }

    #[test]
    fn run_returns_the_lines_of_each_command() {
        let data = sample_chara(4);
        let script = vec![connected(), cleared(), enrolled(), size(4), Some(chunk(&data))];
        assert_eq!(
            run_t(Command::Enroll(19, ENROLL_TEMPLATES_PRODUCTION), script),
            vec!["VEIN RECORD 19 0 DEEDDEED".to_string(), "VEIN RECORD 19 END 4".to_string()]
        );
        assert_eq!(run_t(Command::Identify, vec![connected(), finger(Some(1)), verified(Some(3))]), vec!["VEIN IDENTIFIED 3"]);
        assert_eq!(run_t(Command::Identify, vec![connected(), finger(Some(1)), verified(None)]), vec!["VEIN NOMATCH"]);
        assert_eq!(
            run_t(Command::SyncWrite(chunk_cmd(5, 0, &TEMPLATE_MAGIC)), vec![]),
            vec!["VEIN SYNC WRITE 5 4"]
        );
        assert_eq!(run_t(Command::SyncClear(15), vec![connected(), cleared_ok()]), vec!["VEIN SYNC CLEARED 15"]);
        assert_eq!(
            run_t(Command::Verify(15), vec![connected(), finger(Some(1)), verified(Some(15))]),
            vec!["VEIN VERIFIED 15"]
        );
        assert_eq!(run_t(Command::Verify(15), vec![connected(), finger(Some(1)), verified(None)]), vec!["VEIN NOMATCH"]);
        // 指定外の ID に当たった成功は不一致にし、当たった ID を OTHER= で残す
        assert_eq!(
            run_t(Command::Verify(15), vec![connected(), finger(Some(1)), verified(Some(16))]),
            vec!["VEIN NOMATCH OTHER=16"]
        );
        let mut info = vec![XG_ERR_SUCCESS, 3, 0, 0, 0, 0, 0, 0, 0, 100, 0, 0, 0];
        info.resize(DATA_LEN, 0);
        assert_eq!(
            run_t(Command::SyncInfo, vec![connected(), Some(reply(CMD_GET_ENROLL_INFO, &info))]),
            vec!["VEIN SYNC INFO USERS=3 MAX=100"]
        );
        // 安全レベル: 読む (GET_SYSTEM_INFO の bData[5]) / 書いて読み直す
        let sysinfo = |level: u8| Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_SUCCESS, 1, 2, 0, 1, level, 5, 0, 0]));
        assert_eq!(run_t(Command::Security(None), vec![connected(), sysinfo(1)]), vec!["VEIN SECURITY 1"]);
        let set_ok = || Some(reply(CMD_SET_SECURITY_LEVEL, &[XG_ERR_SUCCESS]));
        assert_eq!(
            run_t(Command::Security(Some(0)), vec![connected(), set_ok(), connected(), sysinfo(0)]),
            vec!["VEIN SECURITY 0"]
        );
        let mut port = FakePort::new(vec![connected(), set_ok(), connected(), sysinfo(2)]);
        assert_eq!(write_security(&mut port, &Timeouts::DEFAULT, 2), Ok(2));
        assert_eq!(port.sent[1], command(CMD_SET_SECURITY_LEVEL, &[2]).to_vec());
        assert_eq!(port.sent[3], command(CMD_GET_SYSTEM_INFO, &[]).to_vec());
        // 失敗コードは ERR の 1 行
        let fail = Some(reply(CMD_SET_SECURITY_LEVEL, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]));
        assert_eq!(run_t(Command::Security(Some(0)), vec![connected(), fail]), vec!["ERR VEIN UNSUPPORTED"]);
        let fail = Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]));
        assert_eq!(run_t(Command::Security(None), vec![connected(), fail]), vec!["ERR VEIN UNSUPPORTED"]);
        let fail = Some(reply(CMD_GET_SYSTEM_INFO, &[XG_ERR_FAIL, 0x05]));
        assert_eq!(run_t(Command::Security(None), vec![connected(), fail]), vec!["ERR VEIN RC=05"]);
        // 失敗は ERR の 1 行だけ (記録は出さない)
        assert_eq!(run_t(Command::SyncClear(15), vec![None]), vec!["ERR VEIN NO_MODULE"]);
        let script = vec![connected(), cleared(), Some(reply(CMD_ENROLL, &[XG_ERR_FAIL, XG_ERR_TIME_OUT]))];
        assert_eq!(run_t(Command::Enroll(19, ENROLL_TEMPLATES_PRODUCTION), script), vec!["ERR VEIN NO_FINGER"]);
        // run は渡された組み立て中のものを使う
        let mut slot = None;
        run_in(&mut slot, Command::SyncWrite(chunk_cmd(5, 0, &TEMPLATE_MAGIC)), vec![]);
        let lines = run_in(&mut slot, Command::SyncWrite(chunk_cmd(5, 4, &[1])), vec![]);
        assert_eq!(lines, vec!["VEIN SYNC WRITE 5 5"]);
    }

    #[test]
    fn module_id_range() {
        assert_eq!(parse_module_id("10"), Some(10));
        assert_eq!(parse_module_id("100"), Some(100));
        // 1 (作業用)・2〜9 (試験用)・範囲外・数字でないものは不可
        for bad in ["1", "2", "9", "0", "101", "", "-10", "+10", "10a", " 10", "99999999999"] {
            assert_eq!(parse_module_id(bad), None, "{bad:?}");
        }
    }

    /// 組み立て済みの slot (WRITE_LINE_MAX ずつ足した)
    fn assembled(id: u32, data: &[u8]) -> Option<TemplateAssembler> {
        let mut slot = None;
        for (i, part) in data.chunks(WRITE_LINE_MAX).enumerate() {
            write_t(&mut slot, &mut FakePort::new(vec![]), chunk_cmd(id, i * WRITE_LINE_MAX, part)).unwrap();
        }
        slot
    }

    #[test]
    fn sync_write_end_splits_by_512_and_resends() {
        let data = sample_chara(600);
        let mut slot = assembled(5, &data);
        // 1 塊目の応答が失敗 → 送り直して通る、2 塊目は 1 回で通る
        let mut port = FakePort::new(vec![connected(), write_ready(), ack_write(false), ack_write(true), ack_write(true)]);
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)).as_deref(), Ok("VEIN SYNC WRITTEN 5 600"));
        // 接続 → WRITE_ENROLL (ID 5、大きさ 600 = 0x258) → WRITE_DATA ×3
        assert_eq!(port.sent.len(), 5);
        assert_eq!(port.sent[1], command(CMD_WRITE_ENROLL, &[5, 0, 0, 0, 0x58, 0x02, 0, 0]).to_vec());
        let mut want = read_data_request(CMD_WRITE_DATA, CMD_WRITE_ENROLL, 0, 512).to_vec();
        want.extend_from_slice(&data[..512]);
        want.extend_from_slice(&checksum(&data[..512]).to_le_bytes());
        assert_eq!(port.sent[2], want);
        assert_eq!(port.sent[3], want);
        let mut want = read_data_request(CMD_WRITE_DATA, CMD_WRITE_ENROLL, 512, 88).to_vec();
        want.extend_from_slice(&data[512..]);
        want.extend_from_slice(&checksum(&data[512..]).to_le_bytes());
        assert_eq!(port.sent[4], want);
    }

    #[test]
    fn sync_write_end_gives_up_after_three_tries() {
        // 無応答・別コマンドの応答・失敗が続くと諦める
        let mut slot = assembled(5, &TEMPLATE_MAGIC);
        let other = Some(reply(CMD_READ_DATA, &[XG_ERR_SUCCESS]));
        let mut port = FakePort::new(vec![connected(), write_ready(), None, other, ack_write(false)]);
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::ReadFail));
        assert_eq!(port.sent.len(), 5);
        // 送信に失敗しても 3 回まで繰り返す (WRITE_DATA は 3 回目以降の送信)
        let mut slot = assembled(5, &TEMPLATE_MAGIC);
        let mut port = FailAt(FakePort::new(vec![connected(), write_ready()]), 3);
        assert_eq!(write_t(&mut slot, &mut port, end_cmd(5)), Err(VeinError::ReadFail));
        assert_eq!(port.0.sent.len(), 5);
    }

    /// 書き込みの後の動作記録の塊 (測定台 2026-12-12 の実物。各行の間に `CONNECT[1]OK!` と空行が混ざる)
    const WRITE_OK_MODE0: [&str; 4] = ["U:99,16240 EXOFFSET CHANGE:3, 2, 189", "pUpdateData: 6 6", "WriteEnroll:98,6,6", "ret = 0"];
    const WRITE_OK_MODE1: [&str; 4] = ["U:99,8156 Size 8124, Encode 1, 0x2000C1E0", "pUpdateData: 0 6", "WriteEnroll:98,6,0", "ret = 0"];
    const WRITE_REFUSED: [&str; 10] = [
        "U:99,16252 Size 16220, Encode 1, 0x2000E188",
        "AES:checksum 0x21C6, 0x1F68",
        "ret = 3",
        "Encode 1, CheckSum 165, 131, size 16220",
        "Size 16220, Encode 1, 0x2000E188",
        "AES:checksum 0x21C6, 0x1F68",
        "ret = 3",
        "Encode 1, CheckSum 165, 131, size 16220",
        "Size 16220, Encode 1, 0x2000E188",
        "AES:checksum 0x21C6, 0x1F68",
    ];

    /// 実物の行を `CONNECT[1]OK!` と空行を挟んでつなぐ (`\0` も混ぜる)
    fn device_log(lines: &[&str]) -> String {
        lines.iter().map(|l| format!("CONNECT[1]OK!\r\n\r\n{l}\r\n\0")).collect()
    }

    #[test]
    fn write_log_line_joins_the_last_write_block() {
        for block in [&WRITE_OK_MODE0[..], &WRITE_OK_MODE1[..]] {
            assert_eq!(write_log_line(99, &device_log(block)), Some(format!("VEIN WRITELOG 99 {}", block.join(" | "))));
        }
        // 断られた回 (3 回試して ret = 3) も 400 文字に収まり、全行が出る
        let mut refused = WRITE_REFUSED.to_vec();
        refused.push("ret = 3");
        let line = write_log_line(99, &device_log(&refused)).unwrap();
        assert_eq!(line, format!("VEIN WRITELOG 99 {}", refused.join(" | ")));
        assert!(line.starts_with(
            "VEIN WRITELOG 99 U:99,16252 Size 16220, Encode 1, 0x2000E188 | AES:checksum 0x21C6, 0x1F68 | ret = 3 | "
        ));
        // 長ければ先頭を残して切る
        let mut long = refused.clone();
        long.extend(&WRITE_REFUSED[1..]);
        let body = long.join(" | ");
        assert!(body.len() > MATCH_LOG_LINE_MAX);
        assert_eq!(write_log_line(99, &device_log(&long)), Some(format!("VEIN WRITELOG 99 {}", &body[..MATCH_LOG_LINE_MAX])));
        // 前の書き込み (別の ID・同じ ID) と照合の行が前にあっても、最後の `U:<id>,` から切る
        let mut before = vec!["U:98,8156 Size 8124", "ret = 0", "PS_GenChar OK", "1:1->A:15, 7,1,2,3,66", "U:99,1 old", "ret = 3"];
        before.extend(WRITE_OK_MODE1);
        assert_eq!(write_log_line(99, &device_log(&before)), Some(format!("VEIN WRITELOG 99 {}", WRITE_OK_MODE1.join(" | "))));
        // `U:<id>,` が無い・別の ID しか無い・前方一致でない
        assert_eq!(write_log_line(99, ""), None);
        assert_eq!(write_log_line(99, &device_log(&["PS_GenChar OK", "ret = 0"])), None);
        assert_eq!(write_log_line(99, &device_log(&["U:98,8156 Size 8124", "ret = 0"])), None);
        assert_eq!(write_log_line(9, &device_log(&WRITE_OK_MODE1)), None);
        assert_eq!(write_log_line(99, "xU:99,1\n"), None);
        // 表示できない文字は落とす
        assert_eq!(write_log_line(5, "U:5,4 \u{1}\u{e9}ok\t\nret = 0\n"), Some("VEIN WRITELOG 5 U:5,4 ok | ret = 0".into()));
    }

    /// END で書いた後の台本 (`tail` は WRITE_DATA の応答の後)
    fn write_end_on(tail: Vec<Option<Vec<u8>>>) -> (Vec<String>, Vec<u8>) {
        let mut slot = assembled(99, &TEMPLATE_MAGIC);
        let mut script = vec![connected(), write_ready()];
        script.extend(tail);
        let mut port = FakePort::new(script);
        let lines = run_on(&mut slot, Command::SyncWrite(end_cmd(99)), &mut port);
        (lines, port.sent.iter().map(|p| p[3]).collect())
    }

    #[test]
    fn sync_write_end_prints_the_write_block_before_the_result() {
        let block = WRITE_OK_MODE1.join(" | ");
        let log = device_log(&WRITE_OK_MODE1);
        // (a) 書けた + 動作記録あり
        let (lines, cmds) = write_end_on(with_debug(vec![ack_write(true)], &log));
        assert_eq!(lines, vec![format!("VEIN WRITELOG 99 {block}"), "VEIN SYNC WRITTEN 99 4".into()]);
        assert_eq!(&cmds[..4], &[CMD_CONNECTION, CMD_WRITE_ENROLL, CMD_WRITE_DATA, CMD_GET_DEBUG]);
        // (b) WRITE_ENROLL を断られた + 動作記録あり
        let refused = device_log(&WRITE_REFUSED);
        let mut slot = assembled(99, &TEMPLATE_MAGIC);
        let script = with_debug(vec![connected(), Some(reply(CMD_WRITE_ENROLL, &[XG_ERR_FAIL, 0x04]))], &refused);
        let lines = run_in(&mut slot, Command::SyncWrite(end_cmd(99)), script);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("VEIN WRITELOG 99 U:99,16252 "));
        assert_eq!(lines[1], "ERR VEIN RC=04");
        // (c2) WRITE_DATA が 3 回とも通らない (READ_FAIL) も読む
        let (lines, cmds) = write_end_on(with_debug(vec![ack_write(false), ack_write(false), ack_write(false)], &log));
        assert_eq!(lines, vec![format!("VEIN WRITELOG 99 {block}"), "ERR VEIN READ_FAIL".into()]);
        assert_eq!(cmds.last(), Some(&CMD_READ_DATA));
        // (c) 動作記録が読めない・塊が無い → 結果の行だけ
        let (lines, cmds) = write_end_on(vec![ack_write(true), Some(reply(CMD_GET_DEBUG, &[XG_ERR_FAIL, XG_ERR_NO_SUPPORT]))]);
        assert_eq!(lines, vec!["VEIN SYNC WRITTEN 99 4"]);
        assert_eq!(cmds.last(), Some(&CMD_GET_DEBUG));
        let (lines, _) = write_end_on(vec![ack_write(true)]);
        assert_eq!(lines, vec!["VEIN SYNC WRITTEN 99 4"]);
        let (lines, _) = write_end_on(with_debug(vec![ack_write(true)], &device_log(&["U:98,8156", "ret = 0"])));
        assert_eq!(lines, vec!["VEIN SYNC WRITTEN 99 4"]);
    }

    #[test]
    fn sync_write_does_not_read_the_log_unless_it_wrote() {
        // (c3) WRITE_ENROLL が時間切れ → GET_DEBUG を送らない
        let mut slot = assembled(99, &TEMPLATE_MAGIC);
        let mut port = FakePort::new(vec![connected(), None]);
        assert_eq!(run_on(&mut slot, Command::SyncWrite(end_cmd(99)), &mut port), vec!["ERR VEIN TIMEOUT"]);
        assert!(port.sent.iter().all(|p| p[3] != CMD_GET_DEBUG));
        // 接続の失敗
        let mut slot = assembled(99, &TEMPLATE_MAGIC);
        let mut port = FakePort::new(vec![None]);
        assert_eq!(run_on(&mut slot, Command::SyncWrite(end_cmd(99)), &mut port), vec!["ERR VEIN NO_MODULE"]);
        assert!(port.sent.iter().all(|p| p[3] != CMD_GET_DEBUG));
        // (d) 塊・順序の誤り・先頭の誤りはモジュールに触らない
        let log = device_log(&WRITE_OK_MODE1);
        let mut slot = None;
        let mut port = FakePort::new(debug_script(log.as_bytes()));
        assert_eq!(run_on(&mut slot, Command::SyncWrite(chunk_cmd(99, 0, &TEMPLATE_MAGIC)), &mut port), vec!["VEIN SYNC WRITE 99 4"]);
        assert_eq!(run_on(&mut slot, Command::SyncWrite(chunk_cmd(99, 8, &[1])), &mut port), vec!["ERR VEIN WRITE_SEQ"]);
        assert_eq!(run_on(&mut slot, Command::SyncWrite(end_cmd(99)), &mut port), vec!["ERR VEIN WRITE_SEQ"]);
        let mut slot = assembled(99, &[0xDE, 0xED, 0xDE, 0xEE]);
        assert_eq!(run_on(&mut slot, Command::SyncWrite(end_cmd(99)), &mut port), vec!["ERR VEIN WRITE_HEADER"]);
        assert!(port.sent.is_empty());
    }

    /// 抜き出した後も capture は今までと同じバイトを同じ順に送る (ID 1)
    #[test]
    fn capture_still_sends_scratch_id_bytes() {
        let data = vec![0xDE, 0xED, 1, 2];
        let mut script = head(4);
        script.push(Some(chunk(&data)));
        script.push(cleared());
        let mut port = FakePort::new(script);
        assert_eq!(run(&mut port), Ok(data));
        assert_eq!(
            port.sent[1],
            command(CMD_CLEAR_ENROLL, &[1, 0, 0, 0]).to_vec()
        );
        assert_eq!(
            port.sent[2],
            command(CMD_ENROLL, &[1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0]).to_vec()
        );
    }

    fn baud_ok() -> Option<Vec<u8>> {
        Some(reply(CMD_SET_BAUDRATE, &[XG_ERR_SUCCESS]))
    }

    #[test]
    fn find_baud_keeps_the_current_speed_when_it_answers() {
        let mut port = FakePort::new(vec![connected()]);
        assert_eq!(find_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST), Some(BAUD_FAST));
        assert!(port.bauds.is_empty());
    }

    #[test]
    fn find_baud_tries_the_other_speeds_fastest_first() {
        // 115200 が黙れば 57600、57600 も黙れば 38400 (残りを速い方から試す)
        let mut port = FakePort::new(vec![None, connected()]);
        assert_eq!(find_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST), Some(57_600));
        assert_eq!(port.bauds, vec![57_600]);
        let mut port = FakePort::new(vec![None, None, connected()]);
        assert_eq!(find_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST), Some(38_400));
        assert_eq!(port.bauds, vec![57_600, 38_400]);
    }

    #[test]
    fn find_baud_goes_back_to_the_current_speed_when_nothing_answers() {
        let mut port = FakePort::new(vec![]);
        assert_eq!(find_baud(&mut port, &Timeouts::DEFAULT, 57_600), None);
        assert_eq!(port.bauds, vec![115_200, 38_400, 19_200, 9_600, 57_600]);
    }

    #[test]
    fn switch_baud_writes_the_index_then_switches_and_reconnects() {
        let mut port = FakePort::new(vec![connected(), baud_ok(), connected()]);
        assert_eq!(switch_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST_INDEX, 57_600), Ok(BAUD_FAST));
        assert_eq!(port.sent[1], command(CMD_SET_BAUDRATE, &[4]).to_vec());
        assert_eq!(port.pauses, vec![BAUD_SETTLE_MS]);
        assert_eq!(port.bauds, vec![BAUD_FAST]);
    }

    #[test]
    fn switch_baud_does_not_switch_when_the_module_refuses() {
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_SET_BAUDRATE, &[XG_ERR_FAIL, 0x10]))]);
        assert_eq!(
            switch_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST_INDEX, 57_600),
            Err(VeinError::Unsupported)
        );
        assert!(port.bauds.is_empty());
        let mut port = FakePort::new(vec![connected(), Some(reply(CMD_SET_BAUDRATE, &[XG_ERR_FAIL, 0x02]))]);
        assert_eq!(
            switch_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST_INDEX, 57_600),
            Err(VeinError::Rc(0x02))
        );
        let mut port = FakePort::new(vec![]);
        assert_eq!(
            switch_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST_INDEX, 57_600),
            Err(VeinError::NoModule)
        );
    }

    #[test]
    fn switch_baud_goes_back_when_the_new_speed_is_silent() {
        let mut port = FakePort::new(vec![connected(), baud_ok(), None]);
        assert_eq!(
            switch_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST_INDEX, 57_600),
            Err(VeinError::NoModule)
        );
        assert_eq!(port.bauds, vec![BAUD_FAST, 57_600]);
    }

    #[test]
    fn bring_up_baud_leaves_a_fast_module_alone() {
        let mut port = FakePort::new(vec![connected()]);
        assert_eq!(bring_up_baud(&mut port, &Timeouts::DEFAULT), (BAUD_FAST, BaudUp::Fast));
        assert_eq!(port.sent.len(), 1);
    }

    #[test]
    fn bring_up_baud_switches_a_factory_module_to_fast() {
        // 115200 は黙る → 57600 で答える → 速度を書く → 115200 で答える
        let mut port = FakePort::new(vec![None, connected(), connected(), baud_ok(), connected()]);
        assert_eq!(bring_up_baud(&mut port, &Timeouts::DEFAULT), (BAUD_FAST, BaudUp::Switched(57_600)));
        assert_eq!(port.bauds, vec![57_600, BAUD_FAST]);
    }

    #[test]
    fn bring_up_baud_keeps_the_found_speed_when_switching_fails() {
        // 57600 で見つかるが、115200 に替えると黙る → 57600 に戻して探し直す
        let mut port = FakePort::new(vec![None, connected(), connected(), baud_ok(), None, connected()]);
        assert_eq!(
            bring_up_baud(&mut port, &Timeouts::DEFAULT),
            (57_600, BaudUp::Kept(57_600, VeinError::NoModule))
        );
        // 探し直しでも答えなければ見つけた速度のまま
        let mut port = FakePort::new(vec![None, connected(), connected(), baud_ok(), None]);
        assert_eq!(
            bring_up_baud(&mut port, &Timeouts::DEFAULT),
            (57_600, BaudUp::Kept(57_600, VeinError::NoModule))
        );
    }

    #[test]
    fn bring_up_baud_reports_no_module() {
        let mut port = FakePort::new(vec![]);
        assert_eq!(bring_up_baud(&mut port, &Timeouts::DEFAULT), (BAUD_FAST, BaudUp::NoModule));
    }

    #[test]
    fn set_baud_is_a_no_op_by_default() {
        // 速度を持たない口 (既定の実装) でも探せる
        let mut port = FailAt(FakePort::new(vec![None, connected()]), 0);
        assert_eq!(find_baud(&mut port, &Timeouts::DEFAULT, BAUD_FAST), Some(57_600));
        assert!(port.0.bauds.is_empty());
    }

    #[test]
    fn test_baud_line_names_the_speed() {
        assert_eq!(test_baud_line(115_200), "VEIN TEST BAUD OK BAUD=115200");
        assert_eq!(BAUD_FAST, 115_200);
    }

    /// 1 本だけの記録 (実機と同じ mode 1、グループ `group`)
    fn fresh_template(seed: u8, group: u8) -> Vec<u8> {
        let mut plane = [0u8; vein_match::PLANE_LEN];
        for (i, b) in plane.iter_mut().enumerate() {
            *b = (i as u32 * 31 + u32::from(seed) * 7).is_multiple_of(3) as u8;
        }
        let rec = vein_match_search::make_record(&[plane], 7, group).unwrap();
        vein_match_search::build_template(&rec, 7, 1, &[]).unwrap()
    }

    /// `t` を [`chunks`] の塊に分けた READ_DATA の応答の並び
    fn data_chunks(t: &[u8]) -> Vec<Option<Vec<u8>>> {
        chunks(t.len()).map(|(off, len)| Some(chunk(&t[off..off + len]))).collect()
    }

    #[test]
    fn complete_fresh_record_rebuilds_the_first_entry_from_the_prefix() {
        for group in [0, 5] {
            let t = fresh_template(3, group);
            assert!(t.len() > FRESH_PREFIX_LEN);
            let rebuilt = complete_fresh_record(&t[..FRESH_PREFIX_LEN]).unwrap();
            assert_eq!(rebuilt.len(), t.len());
            let (_, a) = vein_match_search::parse_template(&t).unwrap();
            let (hdr, b) = vein_match_search::parse_template(&rebuilt).unwrap();
            let used = 0x40 + vein_match_search::ENTRY;
            assert_eq!(a[..used], b[..used]);
            assert_eq!((hdr.mode, hdr.count, hdr.user, hdr.group), (1, 1, 7, group));
            assert_eq!(
                vein_match_search::template_to_charas(&rebuilt).unwrap(),
                vein_match_search::template_to_charas(&t).unwrap()
            );
        }
    }

    #[test]
    fn complete_fresh_record_takes_the_old_aes_header_too() {
        // 旧見出し 0xaaee (8 バイト): 0xaeea の見出し (0xc) の後ろ 4 バイトを落とした形
        let t = fresh_template(4, 0);
        let mut old = t[..0x20].to_vec();
        old.extend_from_slice(&[0xee, 0xaa]);
        old.extend_from_slice(&t[0x22..0x28]);
        old.extend_from_slice(&t[0x2c..FRESH_PREFIX_LEN]);
        let rebuilt = complete_fresh_record(&old).unwrap();
        assert_eq!(
            vein_match_search::template_to_charas(&rebuilt).unwrap(),
            vein_match_search::template_to_charas(&t).unwrap()
        );
    }

    #[test]
    fn complete_fresh_record_rejects_other_shapes() {
        let t = fresh_template(5, 0);
        let p = &t[..FRESH_PREFIX_LEN];
        // 短い / 見出しが違う / mode が 1 でない / AES の見出しが違う / AES の見出しより短い / 1 本目まで届かない
        assert_eq!(complete_fresh_record(&p[..0x1f]), None);
        let mut bad = p.to_vec();
        bad[0] ^= 1;
        assert_eq!(complete_fresh_record(&bad), None);
        let mut bad = p.to_vec();
        bad[6] = 3;
        assert_eq!(complete_fresh_record(&bad), None);
        let mut bad = p.to_vec();
        bad[0x20] = 0;
        assert_eq!(complete_fresh_record(&bad), None);
        assert_eq!(complete_fresh_record(&p[..0x22]), None);
        assert_eq!(complete_fresh_record(&p[..0x20 + 0xc + 0x40]), None);
        // 記録の見出しが違う (magic / 版 / 件数 0)
        for (at, v) in [(0usize, 0u8), (3, 1), (0xd, 0)] {
            let mut rec = vein_match_search::make_record(&[[0u8; vein_match::PLANE_LEN]], 0, 0).unwrap();
            rec[at] = v;
            let t = vein_match_search::build_template(&rec, 0, 1, &[]).unwrap();
            assert_eq!(complete_fresh_record(&t[..FRESH_PREFIX_LEN]), None, "{at}");
        }
    }

    #[test]
    fn read_fresh_record_reads_only_the_prefix() {
        let t = fresh_template(6, 0);
        let mut script = vec![size(t.len())];
        script.extend(data_chunks(&t[..FRESH_PREFIX_LEN]));
        let mut port = FakePort::new(script);
        let got = read_fresh_record(&mut port, &Timeouts::DEFAULT, SCRATCH_ID).unwrap();
        assert_eq!(complete_fresh_record(&t[..FRESH_PREFIX_LEN]), Some(got));
        // READ_ENROLL 1 回 + 先頭の塊だけ (8 KB の 16 塊でなく 3 塊)
        assert_eq!(port.sent.len(), 1 + chunks(FRESH_PREFIX_LEN).count());
        assert_eq!(chunks(FRESH_PREFIX_LEN).count(), 3);
    }

    #[test]
    fn read_fresh_record_falls_back_to_the_whole_record() {
        // 組み直せない形 (見本の登録データ) なら、先頭を読んだ後に全部を読み直す
        let data = sample_chara(2000);
        let mut script = vec![size(data.len())];
        script.extend(data_chunks(&data[..FRESH_PREFIX_LEN]));
        script.extend(data_chunks(&data));
        let mut port = FakePort::new(script);
        assert_eq!(read_fresh_record(&mut port, &Timeouts::DEFAULT, SCRATCH_ID), Ok(data));
    }

    #[test]
    fn read_fresh_record_errors() {
        let t = |script| read_fresh_record(&mut FakePort::new(script), &Timeouts::DEFAULT, SCRATCH_ID);
        assert_eq!(t(vec![Some(reply(CMD_READ_ENROLL, &[XG_ERR_FAIL, 0x07]))]), Err(VeinError::Rc(0x07)));
        assert_eq!(t(vec![size(0)]), Err(VeinError::ReadFail));
        assert_eq!(t(vec![size(CHARA_MAX + 1)]), Err(VeinError::ReadFail));
        assert_eq!(t(vec![]), Err(VeinError::Timeout));
        // 先頭の読み出しに失敗
        assert_eq!(t(vec![size(3000)]), Err(VeinError::ReadFail));
    }

    // ---- 照合の打ち切り (`VEIN CANCEL`、Refs yhonda-ohishi-alc/alc-app#676) ----

    #[test]
    fn identify_gate_cancels_only_a_running_identify() {
        let g = IdentifyGate::default();
        // 走っていなければ印は立たない
        assert_eq!(g.cancel(), CancelOutcome::Idle);
        assert!(!g.is_canceled());
        g.begin();
        assert!(!g.is_canceled());
        assert_eq!(g.cancel(), CancelOutcome::Requested);
        assert!(g.is_canceled());
        assert_eq!(g.cancel(), CancelOutcome::AlreadyRequested);
        // 終われば印も下りる
        g.end();
        assert!(!g.is_canceled());
        assert_eq!(g.cancel(), CancelOutcome::Idle);
        // 照合を始めるたびに前の印を下ろす
        g.begin();
        g.cancel();
        g.begin();
        assert!(!g.is_canceled());
        assert_eq!(CANCEL_IDLE_LINE, "VEIN CANCELED IDLE");
    }

    #[test]
    fn only_identify_and_verify_are_cancelable() {
        for c in [Command::Identify, Command::IdentifyKeep, Command::IdentifyKeepAll, Command::IdentifyKeepLate, Command::Verify(10)] {
            assert!(is_cancelable(&c), "{c:?}");
        }
        for c in [
            Command::Enroll(10, 1),
            Command::SyncClear(10),
            Command::SyncInfo,
            Command::SyncReadStudy(10),
            Command::Security(None),
            Command::Auto(Some(30)),
        ] {
            assert!(!is_cancelable(&c), "{c:?}");
        }
    }

    #[test]
    fn canceled_lines() {
        assert_eq!(err_line(VeinError::Canceled), "ERR VEIN CANCELED");
        // 自動の照合が打ち切られた行
        assert_eq!(auto_line(&err_line(VeinError::Canceled)), "EVT VEIN AUTO ERR CANCELED");
        // 取り消しを持たない口 (既定の `canceled`) は立たない
        assert!(!FailAt(FakePort::new(vec![]), 0).canceled());
    }

    /// 途中経過を捨てる。打ち切りの試験は照合の前に止まって途中経過が出ない回が多いので、試験ごとの
    /// クロージャにせず 1 つの関数にまとめる (出ない回だけの関数を作らない)
    fn no_prompt(_: Prompt) {}

    /// 送った命令の種類
    fn cmds_of(port: &FakePort) -> Vec<u8> {
        port.sent.iter().map(|p| p[3]).collect()
    }

    #[test]
    fn identify_canceled_while_waiting_for_the_finger_does_not_send_verify() {
        // 接続の直後 (指を 1 回も問い合わせる前) に立った
        let mut port = FakePort::canceling_at(vec![connected(), finger(Some(0)), verified(Some(7))], 1);
        assert_eq!(identify(&mut port, &Timeouts::DEFAULT, &mut no_prompt), Err(VeinError::Canceled));
        assert_eq!(cmds_of(&port), vec![CMD_CONNECTION]);
        // 指を待つ途中 (無い → 無い の後) に立った
        let script = vec![connected(), finger(Some(0)), finger(Some(0)), finger(Some(0)), verified(Some(7))];
        let mut port = FakePort::canceling_at(script, 3);
        assert_eq!(identify(&mut port, &Timeouts::DEFAULT, &mut no_prompt), Err(VeinError::Canceled));
        assert_eq!(cmds_of(&port), vec![CMD_CONNECTION, CMD_FINGER_STATE, CMD_FINGER_STATE]);
        assert_eq!(port.pauses, vec![SETTLE_POLL_MS, SETTLE_POLL_MS]);
        // 指が置ききるのを待っている間に立った (VERIFY の直前で止まる)
        let mut port = FakePort::canceling_at(vec![connected(), finger(Some(1)), verified(Some(7))], 2);
        assert_eq!(verify_id(&mut port, &Timeouts::DEFAULT, 10, &mut no_prompt), Err(VeinError::Canceled));
        assert!(!cmds_of(&port).contains(&CMD_VERIFY));
    }

    #[test]
    fn identify_canceled_after_verify_waits_for_the_result_and_drops_it() {
        // VERIFY を送った後に立った: 結果 (当たり) は受けてから捨て、動作記録も読まない
        let mut port = FakePort::canceling_at(vec![connected(), finger(Some(1)), verified(Some(7))], 3);
        assert_eq!(run_on(&mut None, Command::Identify, &mut port), vec!["ERR VEIN CANCELED"]);
        assert_eq!(cmds_of(&port), vec![CMD_CONNECTION, CMD_FINGER_STATE, CMD_VERIFY]);
        let mut port = FakePort::canceling_at(vec![connected(), finger(Some(1)), verified(Some(10))], 3);
        assert_eq!(run_on(&mut None, Command::Verify(10), &mut port), vec!["ERR VEIN CANCELED"]);
    }

    #[test]
    fn identify_keep_canceled_before_verify_still_clears_the_scratch_id_and_restores_the_dup_check() {
        let data = sample_chara(4);
        // 取り消し無しで VERIFY が何回目の送信かを測る
        let mut plain = FakePort::new(keep_script(&data, verified(Some(15))));
        capture_identify(&mut plain, &Timeouts::DEFAULT, &mut no_prompt).unwrap();
        let at = cmds_of(&plain).iter().position(|&c| c == CMD_VERIFY).unwrap();
        // VERIFY の直前に立った: 撮影は済み・作業用 ID は消した後。VERIFY を送らず重複登録の検査を戻す
        let mut script = keep_script(&data, verified(Some(15)));
        script.remove(at); // 送らない VERIFY の応答を抜く
        let mut port = FakePort::canceling_at(script, at);
        assert_eq!(run_on(&mut None, Command::IdentifyKeep, &mut port), vec!["ERR VEIN CANCELED"]);
        let cmds = cmds_of(&port);
        assert!(!cmds.contains(&CMD_VERIFY));
        assert_eq!(cmds[at - 1], CMD_CLEAR_ENROLL);
        assert_eq!(port.sent.last().unwrap(), &command(CMD_SET_DUP_CHECK, &[1]).to_vec());
        // VERIFY の後に立った (KEEP ALL): 結果を受けてから同じく戻す。記録は出さない
        let mut port = FakePort::canceling_at(keep_script(&data, verified(None)), at + 1);
        assert_eq!(run_on(&mut None, Command::IdentifyKeepAll, &mut port), vec!["ERR VEIN CANCELED"]);
        assert_eq!(port.sent.last().unwrap(), &command(CMD_SET_DUP_CHECK, &[1]).to_vec());
    }

    #[test]
    fn identify_keep_late_canceled_ends_with_the_err_line_and_restores_the_dup_check() {
        // 指を待つ間に立った: 重複登録の検査にはまだ触れていない
        let mut port = FakePort::canceling_at(vec![connected(), finger(Some(0)), finger(Some(1))], 2);
        let mut lines = Vec::new();
        identify_keep_late(&mut port, &Timeouts::DEFAULT, &mut no_prompt, &mut |l| lines.push(l));
        assert_eq!(lines, vec!["ERR VEIN CANCELED"]);
        assert_eq!(cmds_of(&port), vec![CMD_CONNECTION, CMD_FINGER_STATE]);
        // 重複を切った後、VERIFY の直前に立った: VERIFY を送らずに戻す
        let mut script = late_head(1, None);
        script.pop();
        script.push(set_dup_ok());
        let mut port = FakePort::canceling_at(script, 4);
        let mut lines = Vec::new();
        run_each(Command::IdentifyKeepLate, &mut None, &mut port, &Timeouts::DEFAULT, &mut no_prompt, &mut |l| lines.push(l));
        assert_eq!(lines, vec!["ERR VEIN CANCELED"]);
        assert_eq!(
            cmds_of(&port),
            vec![CMD_CONNECTION, CMD_FINGER_STATE, CMD_GET_SYSTEM_INFO, CMD_SET_DUP_CHECK, CMD_SET_DUP_CHECK]
        );
        assert_eq!(port.sent.last().unwrap(), &command(CMD_SET_DUP_CHECK, &[1]).to_vec());
    }
}
