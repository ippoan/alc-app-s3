//! Unit NFC (ST25R3916, I2C) 読み取り (issue #84 / #96 / #101 + plan/nfc-card-identity.md)。
//!
//! I2C バスの所有は C++ 側 (components/nfc_shim → M5UnitUnified) に持たせる。
//! ここでは esp-idf-hal の `I2cDriver` を作らず、I2C ポート番号 (I2C_NUM_1) と
//! GPIO 番号だけを FFI 越しに渡す — I2C0 (内部バス、電源IC/タッチ、main.rs) と
//! I2C1 (NFC 専用) を完全分離し、Rust/C++ 二重の I2C ドライバ install を避ける。
//!
//! 配線: DIN Base Port A (SDA=G2 / SCL=G1、AtomS3 ベンチ (crates/atoms3-nfc) と
//! 同一ピン番号)。Port B (旧配線 G8/G9) は issue #84 検討時の暫定割当で、
//! G9 は Base LAN PoE v1.2 の W5500 CS が使うため戻せない。SCL=G1 は Base
//! 本体の DB9 (TX=G1) と衝突するので、その DB9 は使わないこと。ack しなければ
//! `sda`/`scl` の実引数を入替えて再試行すること。
//!
//! 存在検知ゲート + F(交通系IDm)→A(HCE/UID)→B(免許証) 逐次掃引は
//! crates/atoms3-nfc/src/main.rs (issue #96 で実機確認済み) の移植。
//!
//! # ボード非依存 (issue #134)
//!
//! **本モジュールは CoreS3 専用ではない。** I2C ポート番号はピンと同じく
//! 引数で受け、検知の通知は [`NfcEvent`] のコールバックで外へ出す。
//! CoreS3 は「ビープ + 免許証なら `UiCommand::License`」を、NFC タイムカード端末
//! (crates/atoms3-timecard) は「打刻イベントを WS uplink へ積む」を
//! それぞれコールバック側で行う。**読み取りループを写して 3 実装目を作らないこと。**
//!
//! ログ通知 (`SharedStatus::push_event` — 「ログ確認」画面に既存の rs232.rs 等と
//! 同じ形式で表示される) と `EVT NFC_LICENSE` のホスト出力はボード非依存なので
//! 本モジュールに残す。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use esp_idf_svc::hal::delay::FreeRtos;
use esp_idf_svc::hal::gpio::{AnyIOPin, Pin};

use alc_hub_common::status::{now_ms, SharedStatus};
use alc_hub_core::desfire;
use alc_hub_core::nfc_stall;
use alc_hub_core::nfc_sticky::{self, Sticky};
use alc_hub_core::nfc_tap::{TapGate, TapOutcome, DEFAULT_COMMIT_WINDOW_MS};

extern "C" {
    fn nfc_shim_init(i2c_port: i32, sda_gpio: i32, scl_gpio: i32) -> i32;
    fn nfc_shim_scan(
        i2c_port: i32,
        sda_gpio: i32,
        scl_gpio: i32,
        found: *mut u8,
        cap: i32,
        st25_err: *mut i32,
    ) -> i32;
    fn nfc_shim_poll_felica_idm(out_hex: *mut u8, out_cap: i32) -> i32;
    fn nfc_shim_poll_nfca_uid(out_hex: *mut u8, out_cap: i32) -> i32;
    fn nfc_shim_read_license_expiry(
        out_issue: *mut u8,
        issue_cap: i32,
        out_expiry: *mut u8,
        expiry_cap: i32,
    ) -> i32;
    fn nfc_shim_measure_amplitude() -> i32;
    fn nfc_shim_measure_phase() -> i32;
    fn nfc_shim_prepare_mode_b();
    fn nfc_shim_isodep_a_open(out_ats: *mut u8, ats_cap: i32) -> i32;
    fn nfc_shim_isodep_a_transceive(
        cmd: *const u8,
        cmd_len: i32,
        out: *mut u8,
        out_cap: i32,
    ) -> i32;
    fn nfc_shim_isodep_a_close() -> i32;
}

/// 初期化の再試行間隔。Unit の電源投入直後や活線挿抜では ack しないことがあり、
/// **1 度で諦めるとスレッドごと終了して再起動するまで NFC が死ぬ**。画面も
/// スピーカーも無い常設機ではそれに気付けないので、諦めずに待ち続ける
const INIT_RETRY: Duration = Duration::from_secs(5);

/// 初期化を成功するまで再試行する。戻り値は成功したか (現状 `true` のみ —
/// 将来この関数に諦める条件を足すときのための口)。
/// rc が変わったときだけログを出す (5 秒ごとに同じ行を吐き続けない)
fn init_with_retry(i2c_port: i32, sda_num: i32, scl_num: i32, status: &SharedStatus) -> bool {
    let mut last_rc = i32::MIN;
    loop {
        let rc = unsafe { nfc_shim_init(i2c_port, sda_num, scl_num) };
        if rc == 0 {
            return true;
        }
        if rc != last_rc {
            let msg = format!(
                "NFC 初期化失敗 rc={rc} (配線/バス役割 port={i2c_port} sda={sda_num} scl={scl_num} を確認)"
            );
            log::error!("nfc: {msg} — {INIT_RETRY:?} ごとに再試行する");
            alc_hub_common::evtlog::emit(&format!("EVT NFC_INIT_NG rc={rc}"));
            push_event(status, &msg);
            last_rc = rc;
        } else {
            // 2 回目以降もホストには毎回出す (リングには載せない)。ホストがつながる前の 1 回目を
            // 取りこぼしても、キオスクの画面が「NFC 未検出」と出せるように (Refs #352)
            alc_hub_common::hostout::line(&format!("EVT NFC_INIT_NG rc={rc}"));
        }
        FreeRtos::delay_ms(INIT_RETRY.as_millis() as u32);
    }
}

/// 検知したカード。`start` に渡したコールバックへ、読めた分岐ごとに 1 回届く
/// (同じカードを載せっぱなしにしても再通知はしない — dedupe はループ側が持つ)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NfcEvent {
    /// 交通系 IC 等の FeliCa IDm (8 バイトを大文字 hex 16 文字にしたもの)
    Felica { idm: String },
    /// NFC-A の UID (HCE / NTAG 等)
    NfcaUid { uid: String },
    /// 電子車検証 (Type-A ISO-DEP、File 03 を読めたもの、issue #110)。
    /// `cert_no` = 電子車検証管理番号、`vehicle_id` = 車両 ID。**実在する車両の番号** —
    /// 外へ出すのは [`deliver`] の println だけ (リング・遠隔ログ・打刻に載せない)
    CarInspection { cert_no: String, vehicle_id: String },
    /// 従来 IC 運転免許証の PIN なし読み取り (EF 2F01)。日付は YYYYMMDD
    License { issue: String, expiry: String },
    /// 何かかざされたが読めなかった (免許証の途中死・カード引き抜き等)。
    /// rc の意味は [`license_rc_reason`] 参照。カード無し (-2) では届かない
    ReadFailed { rc: i32 },
    /// **確定窓のあいだに 2 枚のカードが見えた** (issue #143)。
    /// どちらの人のタップか決められないので**どちらも登録しない** —
    /// 受け手はエラー表示だけを行い、打刻/点呼のレコードを作らないこと。
    /// 検出できない条件は `alc_hub_core::nfc_tap` のモジュール doc 参照
    MultipleCards,
}

/// 検知通知の受け口。`FnMut` を trait object にせず総称で受けると
/// `start` が呼び出し側ごとに単相化されるだけで済む (vtable も Box も不要)
pub trait NfcSink: Send + 'static {
    fn on_event(&mut self, event: &NfcEvent);
}

impl<F: FnMut(&NfcEvent) + Send + 'static> NfcSink for F {
    fn on_event(&mut self, event: &NfcEvent) {
        self(event)
    }
}

/// 存在検知 (アンテナ振幅) のトリガ閾値。カード無しのベースラインは完全に
/// 安定 (AtomS3 実測: 60サンプル連続でノイズ0)、カード接近で 2 下がる。
/// |amp - baseline| がこの値以上で「何かかざされた」と判定し F→A→B の
/// 逐次ポーリングを開始する (issue #96 続き)。CoreS3 環境固有のベースライン
/// ノイズは heartbeat ログ (tick%100) で実機再確認が必要 (issue #101)
const PRESENCE_DELTA: i32 = 2;

// タップ運用 (かざしてすぐ離す) のため空白時間を最小化 (AtomS3 ベンチと同値)
const POLL_INTERVAL_MS: u32 = 20;

/// トリガ固着の保険: 何も読めないままこの時間が続いたら誤トリガとみなし、
/// ベースラインを**トリガが立つ前の値へ戻す** (温度ドリフト等の自己回復)。
///
/// **★ 既知の読み取り所要より確実に長くすること。**
/// `alc_hub_core::nfc_tap` の実測どおり **免許証は 3.4〜4.1 秒に 1 回しか読めない**。
/// ここが 3 秒だったため、**読める前に再較正が走っていた** (#155 で実機実測):
/// 1 周 448ms → 3 秒では 6 回しか試せないのに、免許証が読めたのは 9 周目 (3922ms)。
/// **「3 回に 1 回しか反応しない」の直接の原因**だったので、実測の上限 4.1 秒に
/// 倍近い余裕を取る。固着したままでも**ポーリングは続く**ので実害は少なく、
/// 逆に短すぎると読める前に打ち切ってしまう — **長い側に倒すのが安全側**
const TRIGGER_STUCK: Duration = Duration::from_secs(8);

/// トリガ後に F/A/B をどの順で回すか (#155 step 4)。**呼び出し側が選ぶ。**
///
/// 1 周 (F → A → B、実測 448ms) の各先頭でモード切替 = **電界断 (10ms) が 3 回**入る。
/// FeliCa は低消費電力で F の窓 1 回で読めるが、免許証 (Type-B、暗号コプロ付き) は
/// F/A の電源断 2 回の直後の B 窓 150ms で WUPB→ATTRIB→APDU×3 を完走する必要があり、
/// 結合が弱いと B 窓の先頭で電源が立ち上がりきらず **痕跡ゼロで落ちる** (実機 4 build:
/// 無反応 4/10, 2/5, 7/10, 8/10。音・常時ポーリング・PSRAM・同時負荷は全て否定済み)。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PollOrder {
    /// F → A → B (従来。検証機 atoms3-nfc 用。CoreS3 も #162 で [`LicenseFirst`](Self::LicenseFirst) に寄せた)
    FelicaFirst,
    /// **B 先行 + B 粘着** (NFC タイムカード端末)。待機中は B モードのまま電界 ON なので、
    /// トリガ後の 1 周目は切替ゼロで B から読む。B が応答した (成功以外の途中死も含む) なら
    /// 次周は F/A を飛ばして **B だけを電界断なしで再試行**する (粘着。解く条件と理由は
    /// `alc_hub_core::nfc_sticky` のモジュール doc)。B が -2 なら F → A を回し、**周末に
    /// B モードへ戻して**待機と次周先頭を B に揃える (戻さないと待機中のモードが A に変わり、
    /// 次周の B で電界断が復活し、存在検知のベースラインも B 前提から外れる)
    LicenseFirst,
}

/// 存在検知 (アンテナ振幅・位相、`PRESENCE_DELTA`) を**カード読み取りのゲートに使うかどうか** (#175)。
///
/// 存在検知は RF ポーリングを省くための最適化にすぎない。ゲートを外しても読めるものは同じで、
/// 変わるのは「待機中も WUPB を打つか」だけ。待機中も電界は ON (`measure_ad` は tx_en を
/// 触らない) なので、増えるのは WUPB の変調と I2C の転送
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PresenceGate {
    /// 振幅・位相がベースラインから動いたときだけ F/A/B を回す (従来。検証機 atoms3-nfc 用)。
    ///
    /// CoreS3 も免許証で点呼を始める (#125) ので同じ穴があり、#162 で LicenseFirst +
    /// AlwaysPoll に寄せた (候補 C)
    Adaptive,
    /// 存在検知でゲートせず**待機中も毎周 poll を回す** (NFC タイムカード端末)。
    ///
    /// 本番機 (VoiceS3R + Unit NFC、振幅 34) の実測 (#175、2026-09-07): 免許証を上から真っ直ぐ
    /// 置いて 4.5 秒保持 ×5 でゲートが開いたのは **1/5** (横から滑らせても 1/5、速い再タップは 5/5)。
    /// 開かない間は heartbeat が `amp=34/34 ph=181/181` のまま = **置き位置・向きによって振幅も
    /// 位相も動かない置き方がある**。ゲートに頼る限り「載せても数秒鳴らない」が残るので、
    /// 読み取り側 (#163 B 先行・粘着 / #167 ATQB / #169 #174 TapGate) が直った今、待機中も B を回す。
    ///
    /// **[`PollOrder::LicenseFirst`] と組んで使う。** B が無応答の待機周は F → A → B 戻しを
    /// [`nfc_sticky::FA_EVERY_CYCLES`] 周に 1 回に間引き、残りは B のまま切替 (電界断) ゼロ。
    /// FelicaFirst と組むと毎周 F → A → B で電界断 3 回/周 (#155 step 3 と同じ条件) になるので
    /// 使わない (構造では禁止しない)。固着復帰 (`TRIGGER_STUCK`) は常時トリガでは意味を失うので
    /// 丸ごと飛ばす。振幅・位相の測定と baseline の追従は続ける (heartbeat の設置診断に使う)
    AlwaysPoll,
}

/// NFC 読み取りスレッドを起動する。
///
/// - `i2c_port`: nfc_shim (C++ 側) に立てさせる I2C ポート番号。**Rust 側で
///   同じポートに `I2cDriver` を作らないこと** (二重 install で abort する)。
///   CoreS3 は内部バスが I2C_NUM_0 なので 1、AtomS3 系は他に I2C を使わないので 0
/// - `sink`: 検知の通知先。`|e: &NfcEvent| { ... }` のクロージャで足りる
pub fn start(
    i2c_port: i32,
    sda: AnyIOPin,
    scl: AnyIOPin,
    order: PollOrder,
    gate: PresenceGate,
    status: SharedStatus,
    sink: impl NfcSink,
) -> Result<()> {
    // Pin::pin() は PinId (u8) を返す。ownership は FFI 側 (C++/M5HAL) が握るため
    // 番号だけ取り出して drop する (esp-idf-hal 側では未使用)
    let sda_num = sda.pin() as i32;
    let scl_num = scl.pin() as i32;
    drop(sda);
    drop(scl);

    // 試験版は携帯との中継の分だけ余裕を持たせる (スタックは PSRAM)
    const STACK: usize = if cfg!(feature = "hce-probe") { 12 * 1024 } else { 8 * 1024 };
    crate::task::name_next_psram(c"nfc", STACK);
    std::thread::Builder::new()
        .name("nfc".into())
        // APDU 組立 (String) + FFI 経由の hex 文字列バッファがあるため rs232.rs と同等
        .stack_size(STACK)
        .spawn(move || run(i2c_port, sda_num, scl_num, order, gate, status, sink))?;
    Ok(())
}

/// I2C を走査した結果 (応答したアドレスと、0x50 の probe の esp_err_t)
fn scan(i2c_port: i32, sda: i32, scl: i32) -> (Vec<u8>, i32) {
    let mut found = [0u8; 8];
    let mut st25_err = 0i32;
    let n = unsafe { nfc_shim_scan(i2c_port, sda, scl, found.as_mut_ptr(), 8, &mut st25_err) };
    let n = n.clamp(0, found.len() as i32) as usize;
    (found[..n].to_vec(), st25_err)
}

/// SDA / SCL の向きを ST25R3916 (0x50) の ack で決める。**応答するまで 2 秒ごとに両方の向きで
/// 走査し続ける** — 起動時に 1 回だけだと、後から電源が来た・挿し直した Unit を逆の向きの
/// まま初期化し続ける (中継基板の J6 で踏んだ)。Grove の 1 番ピンを SDA とするか SCL とするかは
/// 基板・ケーブルで食い違うので、どちらの向きでも受ける。線の状態が変わったときだけ
/// `EVT NFC_PROBE` を 1 行出す。応答が無い間は `EVT NFC_INIT_NG rc=-3` も 1 回だけ出す
/// (alc-app の診断が拾う行。従来は初期化の失敗で出ていた)
fn resolve_pins(i2c_port: i32, sda_num: i32, scl_num: i32, status: &SharedStatus) -> (i32, i32) {
    let mut last = String::new();
    loop {
        let (fwd, fwd_err) = scan(i2c_port, sda_num, scl_num);
        if fwd.contains(&0x50) {
            return (sda_num, scl_num);
        }
        let (rev, rev_err) = scan(i2c_port, scl_num, sda_num);
        // 外のプルアップ (基板の抵抗か Unit 側) が線に来ているか。内部プルダウンで読んで 1 なら
        // 線はつながっている、0 なら J6 から先が浮いている。
        // 内部プルアップで読んで 0 なら、浮いているのではなく GND (か何かの出力) に強く引かれている
        let (pu_sda, pu_scl) = (level_with(sda_num, false), level_with(scl_num, false));
        let (hi_sda, hi_scl) = (level_with(sda_num, true), level_with(scl_num, true));
        let line = format!(
            "EVT NFC_PROBE sda={sda_num} scl={scl_num} found={fwd:02X?} st25_err={fwd_err} \
             swapped_found={rev:02X?} swapped_st25_err={rev_err} \
             ext_pullup={pu_sda},{pu_scl} with_int_pullup={hi_sda},{hi_scl}"
        );
        // 電源の来ていない Unit がぶら下がると、線のノイズで毎回違うアドレスが見える。
        // 出すかどうかは見つかったアドレスではなく線の状態で決める (2 秒ごとに出し続けない)
        let key = format!("{pu_sda}{pu_scl}{hi_sda}{hi_scl}{fwd_err}{rev_err}");
        if key != last {
            if last.is_empty() {
                alc_hub_common::evtlog::emit("EVT NFC_INIT_NG rc=-3");
                push_event(
                    status,
                    &format!("NFC 応答なし (配線/電源 sda={sda_num} scl={scl_num} を確認) — 2s ごとに探す"),
                );
            }
            alc_hub_common::evtlog::emit(&line);
            last = key;
        }
        if rev.contains(&0x50) {
            return (scl_num, sda_num);
        }
        FreeRtos::delay_ms(2000);
    }
}

/// 内部プルダウン (`pullup = false`) か内部プルアップにして読んだレベル。
/// プルダウンで 1 = 外のプルアップが勝っている、プルアップで 0 = 外で強く Low に引かれている。
/// 読んだ後はピンを戻す
fn level_with(gpio: i32, pullup: bool) -> i32 {
    use esp_idf_svc::sys::{
        gpio_get_level, gpio_mode_t_GPIO_MODE_INPUT, gpio_pull_mode_t_GPIO_PULLDOWN_ONLY,
        gpio_pull_mode_t_GPIO_PULLUP_ONLY, gpio_reset_pin, gpio_set_direction, gpio_set_pull_mode,
    };
    // SAFETY: まだ誰も握っていない (I2C バスを立てる前の) ピンを読むだけ
    unsafe {
        gpio_reset_pin(gpio);
        gpio_set_direction(gpio, gpio_mode_t_GPIO_MODE_INPUT);
        gpio_set_pull_mode(
            gpio,
            if pullup {
                gpio_pull_mode_t_GPIO_PULLUP_ONLY
            } else {
                gpio_pull_mode_t_GPIO_PULLDOWN_ONLY
            },
        );
        FreeRtos::delay_ms(2);
        let level = gpio_get_level(gpio);
        gpio_reset_pin(gpio);
        level
    }
}

/// 読み取りループが最後に周回した時刻 (起動からの**秒**、0 = まだ待受に入っていない)。
/// [`start_stall_watch`] が読む。xtensa に 64 bit の atomic が無いので秒の u32 で持つ (閾値 30 秒には足りる)
static LAST_LOOP_S: AtomicU32 = AtomicU32::new(0);

/// 起動からの秒 (0 は「未周回」と区別するため 1 から)
fn now_s() -> u32 {
    ((now_ms() / 1000) as u32).max(1)
}

/// 読み取りループが止まったら再起動する見張りを立てる (Refs #352)。
///
/// 判定は [`nfc_stall::stalled_for`]。止まったら `EVT NFC_STALL` をリングに残して `esp_restart`
/// する (リングはソフトリセットを越えて残るので、後から `LOG DUMP` / get_device_log で読める)。
/// 読み取りが同期の FFI の中で止まるとそのスレッドからは戻れないので、外のスレッドで見る。
///
/// OTA の書き込み中 (`OtaWdtPause` の間) は CPU を専有して NFC が回らないので見ない —
/// 明けた時点を周回したことにして、明けた直後に誤って再起動しない。
/// [`start`] の後に 1 回呼ぶ。止まったときに再起動してよい機だけが呼ぶ
pub fn start_stall_watch() -> Result<()> {
    crate::task::name_next_psram(c"nfc_watch", 4 * 1024);
    std::thread::Builder::new()
        .name("nfc_watch".into())
        .stack_size(4 * 1024)
        .spawn(|| loop {
            FreeRtos::delay_ms(1000);
            // 読み取りの周が止まっていても、預かった番号を期限で消す
            #[cfg(feature = "hce-probe")]
            mnlic_pin::expire();
            let last = LAST_LOOP_S.load(Ordering::Relaxed);
            if alc_hub_common::wdt::ui_paused() {
                if last != 0 {
                    LAST_LOOP_S.store(now_s(), Ordering::Relaxed);
                }
                continue;
            }
            // 携帯との中継中は読み取りの周が最長 30 秒止まる。上限を過ぎたら見張りに戻る
            #[cfg(feature = "hce-probe")]
            if now_s() < relay::UNTIL_S.load(Ordering::Relaxed) {
                LAST_LOOP_S.store(now_s(), Ordering::Relaxed);
                continue;
            }
            let ms = |s: u32| u64::from(s) * 1000;
            if let Some(gap) = nfc_stall::stalled_for(ms(now_s()), ms(last)) {
                log::error!("nfc: 読み取りループが {gap} ms 進んでいない — 再起動する");
                alc_hub_common::evtlog::emit(&format!("EVT NFC_STALL ms={gap}"));
                // 行がシリアルとリングに出切るのを待つ
                FreeRtos::delay_ms(300);
                unsafe { esp_idf_svc::sys::esp_restart() };
            }
        })?;
    Ok(())
}

fn run(
    i2c_port: i32,
    sda_num: i32,
    scl_num: i32,
    order: PollOrder,
    gate: PresenceGate,
    status: SharedStatus,
    mut sink: impl NfcSink,
) {
    let (sda_num, scl_num) = resolve_pins(i2c_port, sda_num, scl_num, &status);
    if !init_with_retry(i2c_port, sda_num, scl_num, &status) {
        return;
    }
    // 画面を持たない機 (atoms3-timecard) では push_event が誰にも見えないので
    // シリアルにも出す。ログは USB CDC がホストに掴まれる前 (起動 1 秒以内) の
    // ぶんが落ちるので、`EVT NFC_READY` は起動後でもコンソールから
    // `LOG DUMP` で拾える (crashlog リングに載る) ことに意味がある
    log::info!("nfc: 待受開始 port={i2c_port} sda={sda_num} scl={scl_num}");
    alc_hub_common::evtlog::emit(&format!(
        "EVT NFC_READY port={i2c_port} sda={sda_num} scl={scl_num}"
    ));
    push_event(&status, "NFC 待受開始 (存在検知ゲート + F→A→B 逐次ポーリング)");
    let license_first = order == PollOrder::LicenseFirst;
    if license_first {
        // 起動マーカー。**NFC_READY より前に置かない** — それより前のコンソール出力は
        // 取りこぼされる (起動直後と es8311 dump_regs 直後の約 200ms)
        alc_hub_common::evtlog::emit("EVT NFC_POLL_ORDER LicenseFirst");
        log::info!("nfc: B 先行 + B 粘着でポーリングする (PollOrder::LicenseFirst)");
        // step 4b: 「まだ載っている」(present) は RF の応答で決める (下の touch の直前)
        alc_hub_common::evtlog::emit("EVT NFC_PRESENT_SRC rf");
    }
    let always_poll = gate == PresenceGate::AlwaysPoll;
    if always_poll {
        // 起動マーカー (同じく NFC_READY より後)
        alc_hub_common::evtlog::emit("EVT NFC_PRESENCE_GATE AlwaysPoll");
        log::info!("nfc: 存在検知をゲートに使わず常時ポーリングする (PresenceGate::AlwaysPoll)");
    }

    // 重複抑止は **debounce**「離れて N ms 経つまで、まだ同じタップ」
    // (alc_hub_core::nfc_tap、issue #103)。
    // 以前は「直前値と違えば発火 / 読めなければ直前値をクリア」のエッジ判定
    // だったが、モバイル FeliCa は応答が断続的で 20ms ポーリングが 1 回
    // 空振りしただけで直前値が消え、**1 タップで 2 回発火**していた。
    // 打刻イベント (#134) では 1 タップが別 seq の 2 行になり、サーバ側の
    // seq 冪等では防げない (別イベントが 2 つ生まれたケースのため) —
    // 1 回かざした人が出勤と退勤を同時に打つ壊れ方になるので端末側で塞ぐ。
    //
    // **判定の足場は「読めたか」ではなく「載っているか」。** カードが載ったままでも
    // 読み取りは頻繁に失敗する (実機ログ: Failed to RequestResponse /
    // SELECT EF 2F01 失敗 / deselect failed が成功の前後に出る)。とくに免許証は
    // 再読が 3.4〜4.1 秒に 1 回しか成功せず、クールダウンを毎回越えて再発火して
    // いた (2026-09-04 実機: 1 枚で 7.5 秒に 3 打刻)。そこで**存在検知が立って
    // いる間は毎周期 touch** し、読み取り失敗を「離れた」と数えない。
    //
    // gate は全系統で 1 つ。分けると「別系統で読めた 2 枚目」を 2 枚と数えられず、
    // 同じカードが読み取りの揺れで別経路に落ちたときも 1 タップ 1 回に収まらない。
    //
    // **発火は遅延確定 (issue #143)。** 読めた時点では `observe` に記録するだけで、
    // 確定窓 (DEFAULT_COMMIT_WINDOW_MS) のあいだに別キーが現れなければ `poll` が
    // Fire を返す。現れたら MultipleCards = **どちらも登録しない** (財布に 2 枚
    // 入っていると、どちらの人の打刻か決められないまま 2 人ぶん記録してしまう)
    //
    // **`observe` には各 poll を打つ直前の時刻も渡す (issue #171)。** 読み取りは同期で、
    // 免許証の APDU は S(WTX) で最大 2 秒、車検証の ISO-DEP も同じ上限。その間 touch も
    // poll も入らないので、読了時刻だけで連続性を見ると載せたままでも cooldown (1 秒) を
    // 超えて新タップ = 二重打刻になる。読めたならその読みを始めた時点で載っていた
    let mut tap_gate: TapGate<NfcEvent> = TapGate::default();
    // -2 (カード無し) は定常状態なのでログしない。未実行センチネルは i32::MIN。
    // **これは失敗ログの抑止専用** — 成功時の発火判定は license_gate が持つ
    let mut last_license_rc = i32::MIN;
    // 読み終えた電子車検証 (issue #110)。載っている間は読み直さない (`CarinsHold` の doc)
    let mut carins_hold: Option<CarinsHold> = None;
    #[cfg(feature = "hce-probe")]
    let mut hce = HceProbe::default();
    #[cfg(feature = "hce-probe")]
    let mut mnlic = MnLicProbe::default();

    // 存在検知のベースライン (-1 = 未較正、初回測定値で初期化)。
    // 振幅はカード系、位相はスマホ系 (モバイルSuica 等、振幅に出にくい) を拾う
    let mut baseline: i32 = -1;
    let mut baseline_ph: i32 = -1;
    let mut triggered_since: Option<Instant> = None;
    // トリガが立つ**直前**のベースライン。固着したときはここへ戻す。
    // **現在値を新しい基準にしてはいけない** — カードが載ったままの値を基準化すると、
    // 以後そのカードは差分を作れず**永久に見えなくなる** (#155 で実機確認)
    let mut baseline_before_trigger: Option<(i32, i32)> = None;
    /// 固着 → 巻き戻し → また固着、が続いた回数。**2 回目で現在値を採る** (#155)
    const STUCK_ROLLBACK_LIMIT: u32 = 2;
    let mut stuck_rollbacks: u32 = 0;
    let mut tick: u32 = 0;
    // LicenseFirst の B 粘着 (遷移は alc_hub_core::nfc_sticky)。cycle は計器用の周回番号
    let mut sticky = Sticky::default();
    let mut cycle: u32 = 0;
    // 計器行 (`nfc cycle=`) は rc / 粘着 / 「B が周を取ったか」/ release のどれかが前周と
    // 変わった周だけ出す。載せっぱなしや常時ポーリングの待機で毎周出すと crashlog のリングを
    // 押し流すため (tuple の中身は周末の `inst` を参照)
    let mut last_inst: Option<(i32, bool, bool, bool)> = None;

    let mut last_alive_ms: u64 = 0;
    loop {
        tick = tick.wrapping_add(1);
        // 見張り (`start_stall_watch`) とホストの画面に、ループが回っていることを知らせる
        LAST_LOOP_S.store(now_s(), Ordering::Relaxed);
        let loop_ms = now_ms().max(1);
        if nfc_stall::alive_due(loop_ms, last_alive_ms) {
            // 周期の行なのでリングには載せない (evtlog の doc)。画面は途絶えたら「NFC 応答なし」にする
            alc_hub_common::hostout::line(&format!("EVT NFC_ALIVE tick={tick}"));
            last_alive_ms = loop_ms;
        }

        // --- 保留の確定 (issue #143) ---
        // **存在検知ゲート (下の `if !triggered { … continue; }`) より前に置くこと。**
        // 下に置くと、カードが離れた周期には到達しない — 1 枚を確定窓より短く
        // かざして離したときに保留が確定せず**打刻が消える** (TapGate 単体テストは
        // 通るのに実機だけで落ちる形)。発火はこの 1 か所に集約する
        deliver(tap_gate.poll(now_ms()), &status, &mut sink);

        // --- 待機: プロトコル非依存の存在検知 (アンテナ振幅+位相) ---
        // モード切替もポーリングも行わず振幅・位相だけを見る。ベースラインは
        // 非トリガ時のみ ±1 ずつ追従させ温度ドリフトを吸収する (カードが
        // 載っている間は追従しないので、置きっぱなしでも基準が汚れない)
        let amp = unsafe { nfc_shim_measure_amplitude() };
        let ph = unsafe { nfc_shim_measure_phase() };
        let mut triggered = false;
        // 存在検知が**測定できたうえで**「載っている」と言えたか。
        // 測定失敗のフォールバック (下の else) は触らない — 測定が壊れている間
        // ずっと touch し続けると、二度と発火しなくなる。
        // **FelicaFirst ではこの present がトリガ中のベースライン凍結に由来する**ので、
        // 位相が動くとカードが離れても張り付く (実機: 読めた 9 タップ中 7 が発火せず)。
        // LicenseFirst は下 (touch の直前) で RF の応答に上書きする。FelicaFirst 側の追随は #162
        let mut present = false;
        if amp >= 0 {
            if baseline < 0 {
                baseline = amp;
            }
            if (amp - baseline).abs() >= PRESENCE_DELTA {
                triggered = true;
                present = true;
            } else {
                baseline += (amp - baseline).signum();
            }
        } else {
            triggered = true; // 測定失敗時は常時ポーリングへフォールバック (安全側)
        }
        if ph >= 0 {
            if baseline_ph < 0 {
                baseline_ph = ph;
            }
            if (ph - baseline_ph).abs() >= PRESENCE_DELTA {
                triggered = true;
                present = true;
            } else {
                baseline_ph += (ph - baseline_ph).signum();
            }
        }

        if tick % 100 == 0 {
            log::info!(
                "nfc heartbeat tick={tick} amp={amp}/{baseline} ph={ph}/{baseline_ph} last_rc={last_license_rc}"
            );
        }

        // 常時ポーリング (#175): 存在検知の当たり外れを読み取りの可否に持ち込まない。
        // 上の amp/ph 判定と baseline の追従はそのまま走らせる (heartbeat の設置診断に使う)。
        // `present` は触らない — LicenseFirst は下 (touch の直前) で RF の応答に上書きする
        let triggered = always_poll || triggered;

        // --- 電子車検証の hold の解除 (A が同じ uid で応答しない状態が続いた) ---
        // **下の `if !triggered { … continue; }` より前に置くこと** — ゲートが閉じた周
        // (カードが離れて振幅が戻った) にも解ける。解いた周にだけタップを区切る
        if carins_hold
            .as_ref()
            .is_some_and(|h| now_ms().saturating_sub(h.last_seen) >= CARINS_HOLD_RELEASE_MS)
        {
            carins_hold = None;
            tap_gate.release();
            if license_first {
                // 待機と次周先頭の B を切替ゼロにする (周末の戻しと同じ)
                unsafe { nfc_shim_prepare_mode_b() };
            }
        }

        if !triggered {
            triggered_since = None;
            FreeRtos::delay_ms(POLL_INTERVAL_MS);
            continue;
        }
        match triggered_since {
            // 固着の保険は存在検知をゲートに使っているときだけ意味がある。常時ポーリングでは
            // 常にトリガなので、放っておくと 8 秒ごとに「固着」と判定して baseline を弄り
            // ログを出し続けるだけになる。`triggered_since` 等は None のまま凍結 (害なし)
            _ if always_poll => {}
            None => {
                triggered_since = Some(Instant::now());
                // 立ち上がりの値を控える。固着したらここへ戻す
                baseline_before_trigger = Some((baseline, baseline_ph));
            }
            Some(t0) if t0.elapsed() > TRIGGER_STUCK => {
                // 固着の抜け方は 2 段構え (#155)。**どちらか一方だけでは破綻する:**
                //
                // 1 回目は**トリガ前の値へ巻き戻す。現在値を基準にしない** —
                // カードが載ったままの値を基準化すると、**以後そのカードが
                // 見えなくなる** (実機で確認)。
                //
                // **2 回続けて固着したら現在値を採る。** 巻き戻しだけにしていたら、
                // 環境が本当にドリフトしたとき (実機: 位相の地合いが 176→181 へ移動)
                // **巻き戻した基準に永久に戻れず、8 秒ごとに固着し続けた**。
                // そのあいだ常時ポーリング状態になり、**読み取りが軒並み失敗する**
                // (`ATTRIB 失敗` / `select 失敗` が続いた)。
                // 「固着してもポーリングは回るから読める」という当初の読みは
                // **実機で否定された** (2026-09-06)。
                let rolled_back = if stuck_rollbacks < STUCK_ROLLBACK_LIMIT - 1 {
                    if let Some((b, bp)) = baseline_before_trigger {
                        baseline = b;
                        baseline_ph = bp;
                    }
                    stuck_rollbacks += 1;
                    true
                } else {
                    // 巻き戻しても直らなかった = 地合いが動いている。現在値を採る
                    baseline = amp;
                    baseline_ph = ph;
                    stuck_rollbacks = 0;
                    false
                };
                log::info!(
                    "nfc presence: トリガ固着 {TRIGGER_STUCK:?} — {} (amp={amp}/{baseline} ph={ph}/{baseline_ph})",
                    if rolled_back {
                        "ベースラインを戻す"
                    } else {
                        "戻しても直らないので現在値を基準にする"
                    }
                );
                triggered_since = None;
                baseline_before_trigger = None;
                FreeRtos::delay_ms(POLL_INTERVAL_MS);
                continue;
            }
            _ => {}
        }

        // --- 何かかざされた: F (交通系IDm、日常の主役) → A (HCE/UID) → B (免許証) ---
        // 軽い方から先に、重い方を後に試す。主要経路の交通系タップが最速になる並び。
        //
        // **★ 実測 (#155、Atom VoiceS3R): F=91ms / A=140ms / B=200ms で 1 周 448ms。**
        // ここは元々「F/A の検出は数ms」と書いてあったが、**実測と 10〜30 倍ずれていた。**
        // この 448ms が「反応まで 1 秒以上」の土台になっている
        // (F/A が何に消えているかは別 issue)。**定数を決めるときはこの実測を見ること。**
        //
        // 各 poll の**あいだにも確定窓の経過を見る** — 1 周 448ms もあるので、
        // ループ先頭でしか見ないと窓 (250ms) が閉じても最大 448ms 発火が遅れる
        // (実機で読了 373ms → 発火 911ms、うち ~290ms がこの待ち)。
        // `TapGate::poll` は「毎周期呼ぶこと」が規約なので、回数を増やすのは安全側
        let mut got = false;
        // 電子車検証の hold 中に、A が同じ uid で応答したか。**B が読めた周と同じ扱い**にする
        // (周の後半で `got` に畳む)。ここで `got` を立てないのは、FelicaFirst の B を
        // hold 中も打つため (`if !got` で飛ばされる)
        let mut held = false;
        cycle = cycle.wrapping_add(1);
        // step 4b (LicenseFirst のみ): この周に実際に打った poll のどれかが応答したか。
        // `present` (tap_gate.touch = 「まだ同じタップ」) をこれで上書きする — 理由は touch の直前
        let mut rf_present = false;
        // 計器行の材料 (周末に 1 行にまとめて出す)
        let mut b_rc = i32::MIN;
        let mut fa = "-";
        let mut sticky_word = "-";
        // F → A を回すか。FelicaFirst は常に回す。LicenseFirst は B の結果と
        // (AlwaysPoll の待機周では) 周回番号の偶奇で決める — `nfc_sticky::run_fa`
        let mut run_fa = true;
        #[cfg(feature = "hce-probe")]
        hce.begin_cycle();
        // B / F を打つ周か。電子車検証の hold 中は CARINS_HOLD_RESCAN_MS に 1 回だけ
        let scan_bf = carins_hold
            .as_mut()
            .map_or(true, |h| h.rescan_due(now_ms()));

        // --- B 先行 (LicenseFirst、#155 step 4) ---
        // 待機中は B モードのまま電界 ON なので、ここは切替 (電界断) ゼロで入れる
        if license_first && scan_bf {
            let rc = poll_license(&mut tap_gate, &mut sink, &mut last_license_rc);
            if rc == 0 {
                got = true;
                // 車検証の上に重ねた免許証が読めた。hold を解き、次周から通常の周に戻す
                carins_hold = None;
            }
            let (next, release) = nfc_sticky::next(sticky, rc);
            sticky = next;
            b_rc = rc;
            rf_present = rc != nfc_sticky::RC_NO_CARD && rc != nfc_sticky::RC_NOT_READY;
            #[cfg(feature = "hce-probe")]
            if rc == nfc_sticky::RC_NOT_LICENSE && carins_hold.is_none() {
                hce.seen("B");
            }
            run_fa = nfc_sticky::run_fa(got, sticky.on, rf_present, always_poll, cycle);
            // skip = B が周を取った (読了 / 粘着)、idle = AlwaysPoll の待機周の間引き
            fa = if run_fa {
                "run"
            } else if got || sticky.on {
                "skip"
            } else {
                "idle"
            };
            sticky_word = release.label(sticky.on);
            deliver(tap_gate.poll(now_ms()), &status, &mut sink);
        }

        // --- F → A (→ B) ---
        // LicenseFirst で読了済み / 粘着中 / AlwaysPoll の間引き周はここを丸ごと飛ばす
        // (電界断ゼロを守る)。ただし電子車検証の hold 中は A を毎周打つ (まだ載っているか)
        if run_fa || carins_hold.is_some() {
            if run_fa && scan_bf {
                let started = now_ms();
                match poll_felica_idm() {
                    Ok(Some(idm)) => {
                        // ここでは発火しない — 確定窓を抜けた後に `deliver` が出す (issue #143)
                        tap_gate.observe(&idm, NfcEvent::Felica { idm: idm.clone() }, started, now_ms());
                        got = true;
                        #[cfg(feature = "hce-probe")]
                        if carins_hold.is_none() {
                            hce.seen("F");
                        }
                        #[cfg(feature = "hce-probe")]
                        mnlic.not_b_only();
                        // 車検証の上に重ねた交通系が読めた。hold を解く
                        carins_hold = None;
                    }
                    // 読めなかったことを理由に状態をクリアしない (issue #103)。
                    // 空振りで状態が消えることが 2 重発火の原因だった
                    Ok(None) => {}
                    Err(e) => log::warn!("nfc: FeliCa poll error: {e:#}"),
                }
            }

            // 確定窓の経過チェック (F の後)。重い A/B に入る前に発火できる
            deliver(tap_gate.poll(now_ms()), &status, &mut sink);

            if !got {
                let started = now_ms();
                match poll_nfca_uid() {
                    // スマホ (HCE) のランダム UID (ISO/IEC 14443-3 §6.4.4: 4B で UID0=0x08) は
                    // **gate に載せない**。載せると同じ周で読めた FeliCa (モバイル Suica) の
                    // IDm と「別のカード 2 枚」(#143) になり、両方捨ててエラー音が鳴る
                    // (実機 2026-09-06: ATQB ゲートで HCE を活性化しなくなった直後から
                    // 確定窓 250ms に IDm と UID が揃うようになった)。打刻 ID としても
                    // 毎回変わって無意味 (#166 は on_card で弾くが、それは gate の後で遅い)
                    Ok(Some(uid)) if alc_hub_core::nfca_uid::is_random_nfca_uid(&uid) => {
                        log::info!("nfc: nfca random UID — gate に載せない");
                        #[cfg(feature = "hce-probe")]
                        hce.seen("A");
                        #[cfg(feature = "hce-probe")]
                        mnlic.not_b_only();
                    }
                    // 保持中の電子車検証がまだ載っている。読み直さない
                    Ok(Some(uid)) if carins_hold.as_ref().is_some_and(|h| h.uid == uid) => {
                        if let Some(h) = carins_hold.as_mut() {
                            h.last_seen = now_ms();
                        }
                        held = true;
                    }
                    Ok(Some(uid)) => {
                        // 乱数でない UID = 普通のカード。この周は携帯として扱わない
                        #[cfg(feature = "hce-probe")]
                        hce.begin_cycle();
                        #[cfg(feature = "hce-probe")]
                        mnlic.not_b_only();
                        // hold 中に別の uid = 別のカード。hold を解き、新しいカードとして読む
                        carins_hold = None;
                        // 電子車検証は Type-A + ISO14443-4 (ISO-DEP) の DESFire (issue #105)。
                        // UID が取れた時点で File 03 まで読んでみて、ISO-DEP でない (NTAG 等) /
                        // 車検証のアプリが無いカードは NFC-A UID として扱う。非対応カードは
                        // RATS 非対応で即座に弾かれるため、タップごとのコストは小さい
                        match read_carins_mgmt() {
                            Ok(rec) => {
                                carins_hold = Some(CarinsHold::new(uid, now_ms()));
                                let key = rec.cert_no.clone();
                                let event = NfcEvent::CarInspection {
                                    cert_no: rec.cert_no,
                                    vehicle_id: rec.vehicle_id,
                                };
                                tap_gate.observe(&key, event, started, now_ms());
                            }
                            // 読み損ねた。PC に再タップを促させる。hold を張るので
                            // 載せたままなら 1 回のタップにつき 1 行だけ出る (値は含まない)
                            Err(CarinsRead::Failed(rc)) => {
                                carins_hold = Some(CarinsHold::new(uid, now_ms()));
                                println!("EVT NFC_CARINS rc={rc}");
                                push_event(&status, "電子車検証 読取失敗");
                            }
                            Err(CarinsRead::NotIsoDep | CarinsRead::NotCarins) => {
                                tap_gate.observe(
                                    &uid,
                                    NfcEvent::NfcaUid { uid: uid.clone() },
                                    started,
                                    now_ms(),
                                );
                            }
                        }
                        got = true;
                    }
                    // issue #103: 空振りで状態をクリアしない (上の FeliCa と同じ理由)
                    Ok(None) => {}
                    Err(e) => log::warn!("nfc: NFC-A poll error: {e:#}"),
                }
            }

            // 確定窓の経過チェック (A の後)。いちばん重い B に入る前に発火できる
            deliver(tap_gate.poll(now_ms()), &status, &mut sink);

            // 携帯の往復の計測。F が読めた周にも打つので `if !got` の外に置く
            #[cfg(feature = "hce-probe")]
            if carins_hold.is_none() {
                hce.run();
            }

            if !got && !license_first && scan_bf {
                if poll_license(&mut tap_gate, &mut sink, &mut last_license_rc) == 0 {
                    got = true;
                    // 車検証の上に重ねた免許証が読めた。hold を解く
                    carins_hold = None;
                }
            }
            if license_first {
                // 周末に B モードへ戻す (PollOrder の doc 参照)。F/A のどちらで
                // 終わっていても、待機と次周先頭の B を切替ゼロにする
                unsafe { nfc_shim_prepare_mode_b() };
            }
        }

        // マイナ免許証の試験。携帯の判定 (上の `hce.run`) が済んでから、B だけのカードにだけ打つ
        #[cfg(feature = "hce-probe")]
        if license_first && carins_hold.is_none() {
            mnlic.on_b(b_rc);
            if mnlic.run(hce.no_type_a()) {
                // 往復の間に応答が途切れたことにして数え直さない
                hce.last_at = now_ms();
            }
        }

        // hold 中に A が同じ uid で応答した周は、読めた周と同じ扱い
        let got = got || held;
        if got {
            triggered_since = None;
            // 読めた = 固着ではない。巻き戻しの回数を数え直す
            stuck_rollbacks = 0;
            // F/A で読めた周も RF が応答している (B は rc で判定済み)
            rf_present = true;
        }

        if license_first {
            // step 4b: 「まだ載っている」は RF の応答で決める (振幅/位相は**ゲートを開く**
            // 役だけに使う。AlwaysPoll ではその役も無く、heartbeat の計器に残るだけ)。位相のベースラインはトリガ中に追従しないので、位相が動いた後は
            // 振幅/位相由来の `present` が張り付き、カードが離れている間も touch が続いて
            // 次のタップが「同じタップ」扱いで debounce に飲まれる (step 4 実機: 読めた
            // 9 タップのうち 7 が発火せず)。LicenseFirst では粘着中の B が毎周 (84ms)
            // 応答するので RF が「載っている」の確実な根拠になる。**FelicaFirst では
            // 免許証が数周に 1 回しか応答しない** (FeliCa / Type-A は毎周応答する) ので
            // 同じ手は使えない → LicenseFirst 限定。
            // 二重打刻の担保: 載ったままの -2 は実測 0/131 周、途中死は最大 1 周 (85ms) で
            // debounce の cooldown (1000ms) に吸収される
            present = rf_present;
            // 離れたことが RF で確定した周 = B (粘着なら -2 ×2 で解けた後) → F → A の
            // 1 周すべて無応答。cooldown を待たずタップを区切り、離した直後の再タップを
            // 別の打刻として受ける (#155、`TapGate::release` の doc)。B だけの周 (~180ms)
            // の 1 回の -2 では解かない — 電界の縁で -2 → 0 と揺れる免許証が新タップになる
            // AlwaysPoll では待機中もこの周が毎回来るが、`release` は区切るものが無ければ
            // no-op で false を返す。計器行の `released=gate` は true の周だけ
            // 電子車検証の hold 中は区切らない (A の空振り 1 周で解けると、載せたまま
            // 次の読みが新タップになる)。hold を解いた周に上で 1 回だけ区切る
            let released_gate =
                !rf_present && run_fa && carins_hold.is_none() && tap_gate.release();
            // 待機中 (AlwaysPoll) に流さないための正規化: -1 (未初期化 / バッファ不足) は
            // -2 と同じ「無応答」に寄せ、fa の run/idle の交互 (待機周で毎周入れ替わる) は
            // 「B が周を取ったか」に置き換える。#169 でタップが区切られた周は必ず出す
            // hold 中に B を打たなかった周 (i32::MIN) も同じく「無応答」に寄せる (B を打った周と交互に出さない)
            let rc_norm = if b_rc == nfc_sticky::RC_NOT_READY || b_rc == i32::MIN {
                nfc_sticky::RC_NO_CARD
            } else {
                b_rc
            };
            let inst = (rc_norm, sticky.on, got || sticky.on, released_gate);
            if last_inst != Some(inst) {
                last_inst = Some(inst);
                log::info!(
                    "nfc cycle={cycle} order=B rc={b_rc} sticky={sticky_word} cycles={} misses={} fa={fa} present=rf:{}{}",
                    sticky.cycles,
                    sticky.misses,
                    u8::from(rf_present),
                    if released_gate { " released=gate" } else { "" }
                );
            }
        }

        // カードが載っている間は「まだ同じタップ」。**読み取り (observe) の後に
        // 置くこと** — 前に置くと、離れていた時間が touch で消えて再タップが
        // 抑止される。確定窓は touch では延びない (延ばすと載せっぱなしで
        // 窓が永久に閉じず 1 回も発火しなくなる — nfc_tap のモジュール doc)
        if present {
            tap_gate.touch(now_ms());
        }

        // 確定窓の経過チェック (B の後)。読めた周のうちに窓が閉じていれば
        // ここで発火し、次の周 (448ms 先) まで待たされない
        deliver(tap_gate.poll(now_ms()), &status, &mut sink);

        FreeRtos::delay_ms(POLL_INTERVAL_MS);
    }
}

// ===== 電子車検証 (DESFire) の管理番号 (issue #110) =====
//
// File 03 に平文・鍵なしで `車両ID/管理番号` が入っている (#234 の計器で実機を測った。
// 形は `alc_hub_core::desfire::MgmtRecord`)。**読んだ値の出口は [`deliver`] の println
// 1 か所だけ** — evtlog::emit (リング・PWALOG・遠隔ログに残る) / log::info! / push_event に
// 値を出さない。⚠ 実在する車両の番号なので、シリアルの出力を issue / PR に貼らないこと

/// 読み取り全体の上限。1 往復の上限 (shim 側 1500ms) は 1 回ぶんの値でしかなく、
/// 手順は SELECT ×2 + ReadData (+ 継ぎ足し) の複数往復なので全体にも上限が要る —
/// その間 TapGate の touch/poll が止まって watchdog にも効く
const CARINS_READ_DEADLINE_MS: u64 = 2_000;
/// 1 フレームの受信バッファ。NFC スレッドは 8KB なので大きくしない
const CARINS_RX_CAP: usize = 264;
/// 車検証の hold を解く無応答時間: A が同じ uid で応答しない状態がこれだけ続いたら「離れた」
const CARINS_HOLD_RELEASE_MS: u64 = 1_000;
/// hold 中に B (免許証) と F (交通系) を打つ間隔。車検証の上に重ねたカードを読むため
const CARINS_HOLD_RESCAN_MS: u64 = 500;

/// 読み終えた (または読み損ねた) 電子車検証を、**載っている間は読み直さない**ための控え。
///
/// 載せたまま毎周 ISO-DEP を開いて File 03 を読み直すと、1 周が数百 ms 伸びて
/// 確定窓・再タップの区切り・免許証の B 窓がすべて遅れる (離して再タップしても
/// 前のタップにまとめられる)。hold 中は A (UID の応答だけ) で「まだ載っているか」を見て、
/// B / F は [`CARINS_HOLD_RESCAN_MS`] に 1 回だけ打つ。解く条件は 3 つ:
/// A が [`CARINS_HOLD_RELEASE_MS`] 同じ uid で応答しない / A が別の uid を返した /
/// B か F でカードが読めた
struct CarinsHold {
    /// A (`poll_nfca_uid`) が返した uid
    uid: String,
    /// A が最後にこの uid で応答した時刻
    last_seen: u64,
    /// hold 中に B / F を最後に打った時刻
    rescanned_at: u64,
}

impl CarinsHold {
    fn new(uid: String, now: u64) -> Self {
        Self { uid, last_seen: now, rescanned_at: now }
    }

    /// B / F を打つ周か。打つなら時刻を控える
    fn rescan_due(&mut self, now: u64) -> bool {
        if now.saturating_sub(self.rescanned_at) < CARINS_HOLD_RESCAN_MS {
            return false;
        }
        self.rescanned_at = now;
        true
    }
}

/// Type-A ISO-DEP セッションの RAII ガード。`Drop` で必ず閉じる —
/// DESFire の「選択中アプリ」は活性化セッションに紐づくので、読み取りの途中で
/// 抜けてもカードを ACTIVE のまま残さない
struct IsoDepA;

impl IsoDepA {
    /// セッションを開く。`Ok((guard, ATS のバイト数))` / `Err(shim の rc)`
    fn open(ats: &mut [u8]) -> Result<(Self, usize), i32> {
        let n = unsafe { nfc_shim_isodep_a_open(ats.as_mut_ptr(), ats.len() as i32) };
        if n < 0 {
            return Err(n);
        }
        Ok((IsoDepA, n as usize))
    }

    /// APDU を 1 往復。`Ok(受信バイト数)` / `Err(shim の rc)`
    fn transceive(&self, cmd: &[u8], out: &mut [u8]) -> Result<usize, i32> {
        let n = unsafe {
            nfc_shim_isodep_a_transceive(
                cmd.as_ptr(),
                cmd.len() as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n < 0 {
            return Err(n);
        }
        Ok(n as usize)
    }
}

impl Drop for IsoDepA {
    fn drop(&mut self) {
        unsafe { nfc_shim_isodep_a_close() };
    }
}

/// 携帯 (HCE) に SELECT AID を 1 往復して時間を測る試験 (ippoan/alc-app#1250)。main に入れない。
///
/// 出力は `EVT NFC_HCE` の println 1 行だけ (リング・遠隔ログ・画面には出さない)。
/// UID・IDm・ATS と応答の生バイトは出さない
#[cfg(feature = "hce-probe")]
#[derive(Default)]
struct HceProbe {
    /// この周で最初に携帯らしい応答をした方式 (B / F / A)。`None` = この周は打たない
    via: Option<&'static str>,
    /// この 1 回 (置いてから離すまで) で最初に応答した時刻
    first_at: u64,
    /// 最後に応答した時刻。0 = まだ無い
    last_at: u64,
    /// この 1 回で打った回数
    tries: u32,
    /// この 1 回で成功したか
    done: bool,
    /// この 1 回で、Type-A が無応答 (-2) で開けなかった回数
    no_a: u32,
}

#[cfg(feature = "hce-probe")]
impl HceProbe {
    /// 独自の AID (F0 "ALCHCE" 01) を選ぶ SELECT
    const SELECT: [u8; 14] = [
        0x00, 0xA4, 0x04, 0x00, 0x08, 0xF0, 0x41, 0x4C, 0x43, 0x48, 0x43, 0x45, 0x01, 0x00,
    ];
    /// 応答がこれだけ途切れたら、次の 1 回として数え直す
    const GAP_MS: u64 = 1_000;
    /// 1 回あたりの失敗の上限 (成功は 1 回まで)
    const MAX_TRIES: u32 = 3;

    /// 周の先頭 (と、普通のカードだと分かったとき) に呼ぶ
    fn begin_cycle(&mut self) {
        self.via = None;
    }

    /// 携帯らしい応答があった
    fn seen(&mut self, via: &'static str) {
        let now = now_ms();
        if self.last_at == 0 || now.saturating_sub(self.last_at) >= Self::GAP_MS {
            self.first_at = now;
            self.tries = 0;
            self.done = false;
            self.no_a = 0;
        }
        self.last_at = now;
        self.via.get_or_insert(via);
    }

    /// 打ち切るまで毎回 Type-A が無応答だったか (= 携帯ではなく Type-B だけのカード)
    fn no_type_a(&self) -> bool {
        self.no_a >= Self::MAX_TRIES
    }

    /// この周に携帯らしい応答があれば 1 往復して 1 行出す
    fn run(&mut self) {
        let Some(via) = self.via else { return };
        if self.done || self.tries >= Self::MAX_TRIES {
            return;
        }
        self.tries += 1;

        let mut ats = [0u8; 64];
        let mut out = [0u8; 64];
        let mut fwi = "-".to_string();
        let mut apdu_ms = "-".to_string();
        let mut tail = String::new();
        let t_open = now_ms();
        let opened = IsoDepA::open(&mut ats);
        let mut t_end = now_ms();
        let open_ms = t_end - t_open;
        let rc = match opened {
            Err(rc) => {
                self.no_a += u32::from(rc == nfc_sticky::RC_NO_CARD);
                rc.to_string()
            }
            Ok((session, _)) if relay::is_on() => {
                relay::run(session, t_end.saturating_sub(self.first_at), open_ms);
                // 応答が GAP_MS 途切れるまで開き直さない
                self.done = true;
                self.last_at = now_ms();
                return;
            }
            Ok((session, n)) => {
                // ATS = TL, T0, [TA], [TB], … 。TB があるときだけ、上位 4 bit が FWI
                if n >= 2 && ats[1] & 0x20 != 0 {
                    let tb = 2 + usize::from(ats[1] & 0x10 != 0);
                    if tb < n {
                        fwi = (ats[tb] >> 4).to_string();
                    }
                }
                let t_apdu = now_ms();
                let res = session.transceive(&Self::SELECT, &mut out);
                t_end = now_ms();
                apdu_ms = (t_end - t_apdu).to_string();
                // 閉じる時間 (電界の入れ直し) は計測に入れない
                drop(session);
                self.last_at = now_ms();
                match res.map(|len| &out[..len]) {
                    Ok(&[0x01, st, hi, lo, 0x90, 0x00]) => {
                        self.done = true;
                        tail = format!(
                            " scr={} lock={} up_ms={}",
                            st & 1,
                            (st >> 1) & 1,
                            u16::from_be_bytes([hi, lo])
                        );
                        "0".to_string()
                    }
                    // AID が無い等の SW だけの応答。SW は出す
                    Ok(&[a, b]) => format!("sw{a:02X}{b:02X}"),
                    Ok(_) => "fmt".to_string(),
                    Err(rc) => rc.to_string(),
                }
            }
        };
        println!(
            "EVT NFC_HCE try={} via={via} since_ms={} open_ms={open_ms} apdu_ms={apdu_ms} rc={rc} fwi={fwi}{tail}",
            self.tries,
            t_end.saturating_sub(self.first_at)
        );
    }
}

/// `nfc_shim_mnlic_probe` の結果 (shim の `MnlicOut` と同じ並び)
#[cfg(feature = "hce-probe")]
#[repr(C)]
#[derive(Default)]
struct MnLicOut {
    step: i32,
    pin: i32,
    left: i32,
    fwi: i32,
    open_ms: i32,
    total_ms: i32,
    sent: i32,
    p2: i32,
    reads: i32,
    done: i32,
    expiry: [u8; 8],
    number: [u8; 16],
    got: [[u8; 8]; 3],
}

#[cfg(feature = "hce-probe")]
extern "C" {
    fn nfc_shim_mnlic_probe(
        out: *mut MnLicOut,
        take_pin: Option<extern "C" fn(*mut u8) -> i32>,
    ) -> i32;
}

/// マイナ免許証の暗証番号を 1 回分だけ RAM に預かる (試験版、ippoan/alc-app#1250)。
///
/// `NFC MNLIC PIN <4 桁>` で受け、[`TTL_MS`] で消す。照合を送る直前に [`take`] が取り出して消すので、
/// 成否に関係なく 1 回しか使えない。保存・ログ・画面には出さず、形が違う行は中身を出さず `ERR` だけ返す
#[cfg(feature = "hce-probe")]
pub mod mnlic_pin {
    use std::sync::{Mutex, MutexGuard};

    use super::now_ms;
    use crate::console::wipe;

    /// 預かる時間
    const TTL_MS: u64 = 60_000;

    struct Slot {
        digits: [u8; 4],
        /// 消す時刻 (起動からの ms)。0 = 預かっていない
        until: u64,
    }

    static SLOT: Mutex<Slot> = Mutex::new(Slot { digits: [0; 4], until: 0 });

    impl Slot {
        fn clear(&mut self) {
            wipe(&mut self.digits);
            self.until = 0;
        }

        fn live(&self) -> bool {
            self.until != 0 && now_ms() < self.until
        }
    }

    fn slot() -> MutexGuard<'static, Slot> {
        SLOT.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// コンソールの 1 行。`MNLIC` を含む行は、打ち間違いも含めてここで受け切る
    /// (他の解析へ渡すと中身が応答やログに出うる)
    pub fn on_line(line: &str) -> bool {
        if !line.as_bytes().windows(5).any(|w| w.eq_ignore_ascii_case(b"MNLIC")) {
            return false;
        }
        let mut s = slot();
        s.clear();
        let reply = match line.strip_prefix("NFC MNLIC PIN ").map(str::as_bytes) {
            Some(d) if d.len() == 4 && d.iter().all(u8::is_ascii_digit) => {
                s.digits.copy_from_slice(d);
                s.until = now_ms() + TTL_MS;
                "OK NFC MNLIC PIN"
            }
            None if line == "NFC MNLIC CLEAR" => "OK NFC MNLIC CLEAR",
            _ => "ERR",
        };
        drop(s);
        println!("{reply}");
        true
    }

    pub(super) fn armed() -> bool {
        slot().live()
    }

    pub(super) fn clear() {
        slot().clear();
    }

    /// 期限が過ぎていたら消す (見張りのスレッドが 1 秒ごとに呼ぶ)
    pub(super) fn expire() {
        let mut s = slot();
        if s.until != 0 && !s.live() {
            s.clear();
        }
    }

    /// 照合を送る直前に shim が 1 回だけ呼ぶ。`out` へ 4 桁を写し、こちらの控えは必ず消す
    pub(super) extern "C" fn take(out: *mut u8) -> i32 {
        let mut s = slot();
        let live = s.live();
        if live {
            // SAFETY: shim が 4 バイト分の書き込み先を渡す
            unsafe { std::ptr::copy_nonoverlapping(s.digits.as_ptr(), out, 4) };
        }
        s.clear();
        i32::from(live)
    }
}

/// マイナ免許証を読む試験 (ippoan/alc-app#1250)。
///
/// 送る命令は shim の中に固定。番号を預かっていなければ「免許の有無」「暗証番号の設定の有無」「残り回数」だけを読み、
/// 預かっていれば ([`mnlic_pin`]) 照合を 1 回だけ送って有効期間の末日・免許情報記録番号・免許の年月日を読む。
/// 出力は `EVT NFC_MNLIC` と、読めたときの `RMNLIC EXP <末日>` / `RMNLIC NO <番号>` /
/// `RMNLIC GOT <二・小・原> <他> <二種>` だけ (println)。番号・PUPI・ATQB と応答の生バイトは出さない。
///
/// 打つのは **Type-B だけに応答するカード**と分かってから。この 1 回で F か A が応答したら打たない
/// (携帯を Type-B で活性化すると FeliCa が数秒黙る)。従来の免許証は途中で落ちても数周で読めるので、
/// 読めない周が続くまで待つ
#[cfg(feature = "hce-probe")]
#[derive(Default)]
struct MnLicProbe {
    /// 最後に応答した時刻。0 = まだ無い
    last_at: u64,
    /// ATQB の FWI が免許証の下限未満 (-8) の応答があった
    low_fwi: bool,
    /// SELECT MF で落ちた (-4) 周の数
    mf_fails: u32,
    /// 免許証として途中で落ちた (-3〜-7) 周の数
    fails: u32,
    /// F か A が応答した / 従来の免許証が読めた。この 1 回は打たない
    blocked: bool,
    tries: u32,
    done: bool,
}

#[cfg(feature = "hce-probe")]
impl MnLicProbe {
    /// 失敗したときの上限
    const MAX_TRIES: u32 = 2;
    /// -4 がこの周数続いたら従来の免許証ではないとみなす (免許証の -4 は稀で、次の周に読める)
    const MF_FAILS: u32 = 3;
    /// 途中で落ちた周がこれだけ続いたら同じくみなす (免許証は遅くても 5〜6 周で読める)
    const FAILS: u32 = 7;

    /// 応答があった。[`HceProbe::GAP_MS`] 途切れていたら次の 1 回として数え直す
    fn touch(&mut self) {
        let now = now_ms();
        if now.saturating_sub(self.last_at) >= HceProbe::GAP_MS {
            *self = Self::default();
        }
        self.last_at = now;
    }

    /// F か A が応答した
    fn not_b_only(&mut self) {
        self.touch();
        self.blocked = true;
    }

    /// この周の B の結果 (打っていない周は `i32::MIN`)
    fn on_b(&mut self, rc: i32) {
        match rc {
            i32::MIN | nfc_sticky::RC_NO_CARD | nfc_sticky::RC_NOT_READY => return,
            _ => self.touch(),
        }
        match rc {
            0 => self.blocked = true,
            nfc_sticky::RC_NOT_LICENSE => self.low_fwi = true,
            _ => {
                self.fails += 1;
                self.mf_fails += u32::from(rc == nfc_sticky::RC_SELECT_MF_FAILED);
            }
        }
    }

    /// 条件がそろっていれば読んで 1 行出す。打ったら `true`。
    /// `no_type_a` = 携帯の試験が Type-A の無応答で打ち切られた
    fn run(&mut self, no_type_a: bool) -> bool {
        // 離れた後に、たまった数だけで打たない
        let present = self.last_at != 0 && now_ms().saturating_sub(self.last_at) < HceProbe::GAP_MS;
        let card = self.mf_fails >= Self::MF_FAILS
            || self.fails >= Self::FAILS
            || (self.low_fwi && no_type_a);
        if !present || !card || self.blocked || self.done || self.tries >= Self::MAX_TRIES {
            return false;
        }
        self.tries += 1;

        let armed = mnlic_pin::armed();
        let mut out = MnLicOut::default();
        let take: Option<extern "C" fn(*mut u8) -> i32> =
            if armed { Some(mnlic_pin::take) } else { None };
        let rc = unsafe { nfc_shim_mnlic_probe(&mut out, take) };
        // 照合を送る前の通信の失敗 (-2〜-8) だけは番号を残し、置き直しか 2 回目で使えるようにする。
        // それ以外 (送った・設定なし・残り 10 回でない・別のカード) は消して、この 1 回を終える
        let spent = armed && (out.sent != 0 || rc >= 0 || rc <= -9);
        if spent {
            mnlic_pin::clear();
        }
        self.done = rc == 0 || spent;
        self.last_at = now_ms();
        let MnLicOut { step, pin, left, fwi, open_ms, total_ms, p2, reads, .. } = out;
        let p2 = if p2 == 0 { "-".to_string() } else { format!("{p2:02X}") };
        let step = ["open", "ap", "ef", "read", "left", "verify", "ef2", "read2"]
            .get(step as usize)
            .copied()
            .unwrap_or("-");
        let rc = if rc > 0 { format!("sw{rc:04X}") } else { rc.to_string() };
        let or_dash = |v: i32| if v < 0 { "-".to_string() } else { v.to_string() };
        println!(
            "EVT NFC_MNLIC step={step} rc={rc} pin={} left={} p2={p2} fwi={} open_ms={open_ms} total_ms={total_ms} reads={reads}",
            or_dash(pin),
            or_dash(left),
            or_dash(fwi)
        );
        for (name, value) in [("EXP", &mut out.expiry[..]), ("NO", &mut out.number[..])] {
            let digits = value.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 {
                println!("RMNLIC {name} {}", String::from_utf8_lossy(&value[..digits]));
            }
            crate::console::wipe(value);
        }
        // 途中で切れたときの「-」を「無い」と読まれないよう、最後までたどれたときだけ出す
        if out.done != 0 {
            let text = |v: &[u8; 8]| {
                let len = v.iter().position(|&b| b == 0).unwrap_or(v.len());
                String::from_utf8_lossy(&v[..len]).into_owned()
            };
            let [a, b, c] = &out.got;
            println!("RMNLIC GOT {} {} {}", text(a), text(b), text(c));
        }
        out.got.iter_mut().for_each(|v| crate::console::wipe(v));
        true
    }
}

/// USB の先の PC と携帯のあいだで APDU をそのまま中継する (試験版、ippoan/alc-app#1250)。
///
/// 規格の処理は PC 側が持つ。中身は `RAPDU` の行にだけ出す (log・リング・画面に出さない)。
/// 行の決まり: `NFC RELAY ON|OFF|CLOSE` / `NFC APDU <hex>` → `RAPDU <hex> ms=<n>` か
/// `RAPDU ERR rc=<rc>`、開閉は `EVT NFC_RELAY OPEN …` / `EVT NFC_RELAY CLOSED reason=…`
#[cfg(feature = "hce-probe")]
pub mod relay {
    use std::collections::VecDeque;
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard};
    use std::time::Duration;

    use super::{now_ms, now_s, IsoDepA, LAST_LOOP_S};

    extern "C" {
        fn nfc_shim_relay_begin() -> i32;
        fn nfc_shim_relay_transceive(
            cmd: *const u8,
            cmd_len: i32,
            out: *mut u8,
            out_cap: i32,
            budget_ms: u32,
        ) -> i32;
    }

    /// PC から指示が無いまま閉じるまでの時間
    const IDLE_MS: u64 = 2_000;
    /// 1 回の中継の上限
    const MAX_MS: u64 = 30_000;
    /// APDU の長さ (短い APDU: 見出し 4 〜 見出し 5 + 本文 255 + Le 1)
    const CMD_LEN: std::ops::RangeInclusive<usize> = 4..=261;
    /// 応答の上限 (本文 256 + SW 2)
    const RSP_CAP: usize = 258;
    /// 返事を待たずに送られた APDU をためる数
    const QUEUE: usize = 4;

    /// セッションが無い (shim の rc と同じ番号)
    const RC_NO_SESSION: i32 = -7;
    /// 引数不正 (16 進でない・長さが範囲外・ためすぎ)
    const RC_BAD: i32 = -1;
    /// 持ち時間切れ
    const RC_EXPIRED: i32 = -8;

    /// 中継中、読み取りの止まりを見張りに数えさせない期限 (起動からの秒、0 = 中継していない)
    pub(super) static UNTIL_S: AtomicU32 = AtomicU32::new(0);

    struct State {
        on: bool,
        open: bool,
        host_close: bool,
        queue: VecDeque<Vec<u8>>,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        on: false,
        open: false,
        host_close: false,
        queue: VecDeque::new(),
    });
    static WAKE: Condvar = Condvar::new();

    fn state() -> MutexGuard<'static, State> {
        STATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 行頭から 1 回の書き込みで出す (途中に他の行が割り込まないように)
    fn emit(text: &str) {
        print!("{}", format!("\n{text}\n"));
    }

    fn emit_err(rc: i32) {
        emit(&format!("RAPDU ERR rc={rc}"));
    }

    fn decode_hex(s: &str) -> Option<Vec<u8>> {
        let nibble = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        let b = s.as_bytes();
        if b.len() % 2 != 0 {
            return None;
        }
        b.chunks_exact(2).map(|p| Some(nibble(p[0])? << 4 | nibble(p[1])?)).collect()
    }

    /// コンソールの 1 行。中継の命令なら処理して `true`
    pub fn on_line(line: &str) -> bool {
        match line {
            "NFC RELAY ON" => {
                state().on = true;
                emit("OK NFC RELAY ON");
            }
            "NFC RELAY OFF" => {
                let mut st = state();
                st.on = false;
                st.host_close = st.open;
                drop(st);
                WAKE.notify_one();
                emit("OK NFC RELAY OFF");
            }
            "NFC RELAY CLOSE" => {
                let mut st = state();
                st.host_close = st.open;
                drop(st);
                WAKE.notify_one();
            }
            _ => {
                let Some(hex) = line.strip_prefix("NFC APDU ") else {
                    return false;
                };
                let cmd = decode_hex(hex.trim()).filter(|c| CMD_LEN.contains(&c.len()));
                let mut st = state();
                let rc = match cmd {
                    _ if !st.open => RC_NO_SESSION,
                    Some(cmd) if st.queue.len() < QUEUE => {
                        st.queue.push_back(cmd);
                        0
                    }
                    _ => RC_BAD,
                };
                drop(st);
                if rc == 0 {
                    WAKE.notify_one();
                } else {
                    emit_err(rc);
                }
            }
        }
        true
    }

    pub(super) fn is_on() -> bool {
        state().on
    }

    enum Next {
        Apdu(Vec<u8>),
        Close(&'static str),
    }

    /// 次の指示を待つ。`idle_at` / `max_at` を過ぎたら閉じる理由を返す
    fn next(idle_at: u64, max_at: u64) -> Next {
        let mut st = state();
        loop {
            if st.host_close {
                return Next::Close("host");
            }
            let now = now_ms();
            if now >= max_at {
                return Next::Close("max");
            }
            if let Some(cmd) = st.queue.pop_front() {
                return Next::Apdu(cmd);
            }
            if now >= idle_at {
                return Next::Close("idle");
            }
            let wait = Duration::from_millis(idle_at.min(max_at) - now);
            st = WAKE.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// 開いた ISO-DEP を PC に預け、閉じるまで戻らない (最長 [`MAX_MS`])
    pub(super) fn run(session: IsoDepA, since_ms: u64, open_ms: u64) {
        let max_at = now_ms() + MAX_MS;
        UNTIL_S.store(now_s() + (MAX_MS / 1000) as u32 + 5, Ordering::Relaxed);
        // 失敗 (-7) は次の往復が同じ rc を返すので、ここでは見ない
        unsafe { nfc_shim_relay_begin() };
        {
            let mut st = state();
            st.open = true;
            st.host_close = false;
            st.queue.clear();
        }
        emit(&format!("EVT NFC_RELAY OPEN since_ms={since_ms} open_ms={open_ms}"));

        let mut out = vec![0u8; RSP_CAP];
        let mut idle_at = now_ms() + IDLE_MS;
        let reason = loop {
            let cmd = match next(idle_at, max_at) {
                Next::Apdu(cmd) => cmd,
                Next::Close(reason) => break reason,
            };
            let t0 = now_ms();
            let n = unsafe {
                nfc_shim_relay_transceive(
                    cmd.as_ptr(),
                    cmd.len() as i32,
                    out.as_mut_ptr(),
                    out.len() as i32,
                    max_at.saturating_sub(t0) as u32,
                )
            };
            let ms = now_ms() - t0;
            if n < 0 {
                emit_err(n);
                break if n == RC_EXPIRED { "max" } else { "link" };
            }
            let mut text = String::with_capacity(RSP_CAP * 2 + 24);
            text.push_str("RAPDU ");
            for b in &out[..n as usize] {
                let _ = write!(text, "{b:02X}");
            }
            let _ = write!(text, " ms={ms}");
            emit(&text);
            idle_at = now_ms() + IDLE_MS;
        };

        drop(session);
        let left = {
            let mut st = state();
            st.open = false;
            st.host_close = false;
            std::mem::take(&mut st.queue)
        };
        // 閉じる間際に届いた APDU にも必ず返事をする
        for _ in left {
            emit_err(RC_NO_SESSION);
        }
        emit(&format!("EVT NFC_RELAY CLOSED reason={reason}"));
        LAST_LOOP_S.store(now_s(), Ordering::Relaxed);
        UNTIL_S.store(0, Ordering::Relaxed);
    }
}

/// EVT 行に出す rc トークン (DESFire の `91 xx` の xx)
fn carins_rc(st: desfire::Status) -> String {
    match st {
        desfire::Status::Ok => "00".to_string(),
        desfire::Status::MoreFrames => "AF".to_string(),
        desfire::Status::Error(x) => format!("{x:02X}"),
        desfire::Status::NotDesfire([a, b]) => format!("nd{a:02X}{b:02X}"),
        desfire::Status::TooShort => "short".to_string(),
    }
}

/// 1 コマンドの往復の失敗
enum Exchange {
    /// カードが status で断った (応答は届いている)
    Refused(desfire::Status),
    /// 応答が届かない / 時間切れ (rc トークン)
    Link(String),
}

impl Exchange {
    fn rc(self) -> String {
        match self {
            Exchange::Refused(st) => carins_rc(st),
            Exchange::Link(rc) => rc,
        }
    }
}

/// 1 コマンドを送り、`91 AF` で切れていれば `90 AF` を送って継ぎ足す
/// (`IsoDEP::transceiveAPDU` は `61xx`/`6Cxx` しか追従しない)。`Ok(データ部)`
fn carins_exchange(session: &IsoDepA, cmd: &[u8], deadline: u64) -> Result<Vec<u8>, Exchange> {
    let mut out = [0u8; CARINS_RX_CAP];
    let mut acc: Vec<u8> = Vec::new();
    let mut next = cmd.to_vec();
    loop {
        if now_ms() > deadline {
            return Err(Exchange::Link("deadline".to_string()));
        }
        let n = session
            .transceive(&next, &mut out)
            .map_err(|rc| Exchange::Link(format!("s{rc}")))?;
        match desfire::accumulate(&mut acc, &out[..n]) {
            desfire::ReadStep::Done(data) => return Ok(data),
            desfire::ReadStep::NeedMore => next = desfire::additional_frame(),
            desfire::ReadStep::Failed(st) => return Err(Exchange::Refused(st)),
        }
    }
}

/// [`read_carins_mgmt`] が管理番号を返せなかった理由
enum CarinsRead {
    /// ISO-DEP のセッションを開けない (NTAG 等の UID だけのタグ) → NFC-A UID として扱う
    NotIsoDep,
    /// ISO-DEP だが、登録車・軽のどちらのアプリもカードが断った → NFC-A UID として扱う
    NotCarins,
    /// 電子車検証として読めなかった (途中で応答が切れた / File 03 が読めない・形が違う)。
    /// rc トークン (値を含まない) を `EVT NFC_CARINS rc=` で PC へ出し、再タップを促す
    Failed(String),
}

/// 電子車検証の File 03 を読む: ISO-DEP を開く → SELECT F33011 (断られたら F33018) →
/// ReadData(03) → [`desfire::parse_mgmt_record`]
fn read_carins_mgmt() -> Result<desfire::MgmtRecord, CarinsRead> {
    let deadline = now_ms() + CARINS_READ_DEADLINE_MS;
    let mut ats = [0u8; 64];
    let (session, _) = IsoDepA::open(&mut ats).map_err(|_| CarinsRead::NotIsoDep)?;

    let mut selected = false;
    for aid in [desfire::AID_REGISTERED, desfire::AID_KEI] {
        match carins_exchange(&session, &desfire::select_application(aid), deadline) {
            Ok(_) => {
                selected = true;
                break;
            }
            // このアプリは無い。次の候補へ
            Err(Exchange::Refused(_)) => {}
            // 応答が切れた / 時間切れ。電子車検証の読み損ないかもしれないので
            // NFC-A UID (= 打刻) に落とさず、再タップを促す側に倒す
            Err(Exchange::Link(rc)) => return Err(CarinsRead::Failed(rc)),
        }
    }
    if !selected {
        return Err(CarinsRead::NotCarins);
    }

    let data = carins_exchange(
        &session,
        &desfire::read_data(desfire::FILE_NO_MGMT, 0, 0),
        deadline,
    )
    .map_err(|e| CarinsRead::Failed(e.rc()))?;
    desfire::parse_mgmt_record(&data).map_err(|e| CarinsRead::Failed(format!("parse{e:?}")))
}

/// B (免許証) を 1 回読み、読めたら gate に載せる。戻り値は shim の rc (0 = 読了)。
/// F/A/B の順序に依らず B の後始末は同じなので、[`PollOrder`] の両方から呼ぶ
fn poll_license(
    tap_gate: &mut TapGate<NfcEvent>,
    sink: &mut impl NfcSink,
    last_license_rc: &mut i32,
) -> i32 {
    // 読み始めの時刻。S(WTX) で読了が 2 秒先になっても、載っていた証拠はここ (issue #171)
    let started = now_ms();
    let (rc, issue, expiry) = read_license_expiry();
    if rc == 0 {
        // 免許証も同じ gate に載せる (issue #103)。key は交付日 +
        // 有効期限 = alc-app タブレットが使う employees.nfc_id と同じ 16 桁
        let key = format!("{issue}{expiry}");
        tap_gate.observe(&key, NfcEvent::License { issue, expiry }, started, now_ms());
    } else if rc != nfc_sticky::RC_NO_CARD {
        if rc != nfc_sticky::RC_NOT_READY {
            // カードは応答したが読了しなかった (途中死 / 免許証以外の Type-B)。読み取りの
            // あいだ (S(WTX) で最大 2 秒) は poll も touch も入らないので、この直後の
            // `poll` の expire が「cooldown のあいだ何も見ていない」と last を消す前に
            // 「まだ載っている」を記録する (issue #171)。読了なら observe が since で同じことをする
            tap_gate.touch(now_ms());
        }
        if rc != *last_license_rc {
            // 途中死はカード引き抜き等でも出る
            log::warn!("nfc: 免許証 読み取り失敗 rc={rc} ({})", license_rc_reason(rc));
            sink.on_event(&NfcEvent::ReadFailed { rc });
        }
    }
    *last_license_rc = rc;
    rc
}

fn poll_felica_idm() -> Result<Option<String>> {
    let mut buf = [0u8; 32];
    let n = unsafe { nfc_shim_poll_felica_idm(buf.as_mut_ptr(), buf.len() as i32) };
    if n == 0 {
        return Ok(None);
    }
    if n < 0 {
        bail!("nfc_shim_poll_felica_idm rc={n}");
    }
    Ok(Some(
        String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
    ))
}

fn poll_nfca_uid() -> Result<Option<String>> {
    let mut buf = [0u8; 32];
    let n = unsafe { nfc_shim_poll_nfca_uid(buf.as_mut_ptr(), buf.len() as i32) };
    if n == 0 {
        return Ok(None);
    }
    if n < 0 {
        bail!("nfc_shim_poll_nfca_uid rc={n}");
    }
    Ok(Some(
        String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
    ))
}

/// 従来 IC 運転免許証の PIN なし有効期限読み取り (EF 2F01)。戻り値は
/// (rc, 交付日, 有効期限)。rc==0 のときのみ日付が有効
fn read_license_expiry() -> (i32, String, String) {
    let mut issue = [0u8; 16];
    let mut expiry = [0u8; 16];
    let rc = unsafe {
        nfc_shim_read_license_expiry(
            issue.as_mut_ptr(),
            issue.len() as i32,
            expiry.as_mut_ptr(),
            expiry.len() as i32,
        )
    };
    if rc != 0 {
        return (rc, String::new(), String::new());
    }
    (rc, cstr_bytes_to_str(&issue), cstr_bytes_to_str(&expiry))
}

fn cstr_bytes_to_str(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// components/nfc_shim/nfc_shim.cpp の nfc_shim_read_license_expiry() コメント準拠
pub fn license_rc_reason(rc: i32) -> &'static str {
    match rc {
        0 => "OK",
        -1 => "初期化未完了 or バッファ不足",
        -2 => "カード無し",
        -3 => "ATTRIB 失敗",
        -4 => "SELECT MF 失敗 (免許証以外の Type-B カードの可能性)",
        -5 => "SELECT EF 2F01 失敗",
        -6 => "READ BINARY 失敗",
        -7 => "データ長が想定より短い (EF 長が事前想定と違う、実機で要再調整)",
        -8 => "免許証以外の Type-B (ATQB の FWI)",
        _ => "不明なエラーコード",
    }
}

/// 確定した [`TapOutcome`] を外へ出す **唯一の口** (issue #143)。
///
/// 読み取り 4 経路それぞれが `sink.on_event` を呼んでいた形をここへ集約した。
/// 分散していると、遅延確定 (確定窓の経過待ち) を挟んだときに「どの経路が
/// 発火済みか」が経路の数だけ増えて追えなくなる。
///
/// `push_event` はイベントログ (UI/WS) 行のみで serial には出ないので、
/// `log::info!` を並置して scripts/nfc_serial_beep.py (COM 監視、既定
/// `--match "NFC|免許|IDm"`) で検知音を鳴らせるようにする (issue #101)。
fn deliver(outcome: TapOutcome<NfcEvent>, status: &SharedStatus, sink: &mut impl NfcSink) {
    let event = match outcome {
        TapOutcome::Idle => return,
        TapOutcome::MultipleCards => {
            // 端末内で完結させる (サーバへは送らない)。受け手が LED/ブザーで出す
            log::warn!(
                "nfc: 確定窓 {DEFAULT_COMMIT_WINDOW_MS}ms に 2 枚 — どちらも登録しない (issue #143)"
            );
            push_event(status, "カードが 2 枚 — 1 枚だけかざしてください");
            sink.on_event(&NfcEvent::MultipleCards);
            return;
        }
        TapOutcome::Fire(event) => event,
    };
    match &event {
        NfcEvent::Felica { idm } => {
            log::info!("NFC IDm={idm}");
            push_event(status, &format!("NFC IDm={idm}"));
        }
        NfcEvent::CarInspection { cert_no, vehicle_id } => {
            push_event(status, "電子車検証 検知");
            // ホストへ番号を渡す (PC が点呼の記録に載せる)。**値の出口はこの println だけ** —
            // リング・PWALOG・遠隔ログ・イベントログには値を出さない (public repo、実在の車両)
            println!("EVT NFC_CARINS mgno={cert_no} carid={vehicle_id}");
        }
        NfcEvent::NfcaUid { uid } => {
            log::info!("NFC-A UID={uid}");
            push_event(status, &format!("NFC-A UID={uid}"));
        }
        NfcEvent::License { issue, expiry } => {
            log::info!("免許証 交付 {issue} 期限 {expiry}");
            push_event(status, &format!("免許証 交付 {issue} 期限 {expiry}"));
            // ホストにも通知 (画面遷移は UI が判断する)
            println!("EVT NFC_LICENSE issue={issue} expiry={expiry}");
        }
        // gate を通らないので Fire では来ない (ReadFailed は読み取りループが直接出す)
        NfcEvent::ReadFailed { .. } | NfcEvent::MultipleCards => {}
    }
    sink.on_event(&event);
}

fn push_event(status: &SharedStatus, line: &str) {
    if let Ok(mut st) = status.lock() {
        st.push_event(now_ms(), line);
    }
}
