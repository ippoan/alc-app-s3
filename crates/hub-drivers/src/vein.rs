//! 指静脈モジュール (Waveshare Finger Vein Scanner Module) の UART ドライバ
//! (Vein Station、ippoan/vein-match#20)。
//!
//! 手順 (接続 → 作業用 ID に 1 回登録 → 登録データの分割読み → 削除) とパケットの検査は
//! `alc_hub_core::vein` (host test 付き) が持ち、ここは次の 4 つだけ:
//!
//! - UART を開き、[`alc_hub_core::vein::Port`] として渡す
//! - `VEIN CAPTURE` を受けて読み取る専用スレッド。結果は 1 行
//!   (`VEIN CHARA <hex>` / `ERR VEIN <reason>`) でホストへ出す
//! - `VEIN TEST ENROLL|VERIFY|CLEAR <id>` / `VEIN TEST CAPACITY` / `VEIN TEST SYSINFO` / `VEIN TEST IMAGE` / `VEIN TEST DEBUG` (試験用): モジュール自身の登録と
//!   照合で撮像を確かめる診断。同じ読み取りスレッドで直列に捌く (結果は `VEIN TEST …` / `ERR VEIN <reason>`)
//! - 本番の口 `VEIN ENROLL <id>` / `VEIN IDENTIFY` / `VEIN SYNC WRITE|CLEAR …` (ippoan/alc-app#436 の
//!   M-b): 手順と行は `alc_hub_core::vein::run`。同じスレッドで直列に捌き、返った行をそのまま出す。
//!   `SYNC WRITE` の組み立て中のデータはこのスレッドが持つ。**記録を出すのは `VEIN RECORD` 行だけ**
//!   (受けたデータ・読んだ記録はログに出さない)
//! - `VEIN SAY <x>` を再生スレッド (speaker) へ取り次ぐ
//! - `VEIN CANCEL`: 走っている照合を打ち切る。**列に積まない** (積むと照合が終わるまで残って効かない) —
//!   console が共有の印 ([`proto::IdentifyGate`]) を直接立て、照合の手順が指を待つ間と VERIFY の前後で見る
//!   (Refs yhonda-ohishi-alc/alc-app#676)
//!
//! **指の見張り** (ippoan/alc-app#436): 読み取りスレッドは依頼が無い回だけ指の有無を
//! 問い合わせ ([`proto::FingerWatch`])、「無い → 有る」に変わったときに `EVT VEIN FINGER` を
//! 1 行出す。照合 (`VEIN CAPTURE`) を始めるのは画面。ただし画面が `VEIN AUTO ON <秒>` で有効にした間は、
//! `EVT VEIN FINGER` の直後にこのスレッドが自分で素の `VEIN IDENTIFY` を走らせ、結果を `EVT VEIN AUTO …` で
//! 出す ([`proto::AutoIdentify`]、ippoan/alc-app#813)。UART に触るのはこのスレッドだけなので、
//! 読み取り中は問い合わせない (直列)。非対応 (`01 10`) なら `EVT VEIN FINGER UNSUPPORTED`
//! を 1 回出して見張りをやめる
//!
//! **案内音声は読み取りと切り離してある** — 何をいつ鳴らすか (登録の 2 回読み・照合の
//! 失敗時など) はホスト (alc-app) が決める。`VEIN SAY` は読み取り中でも
//! すぐ鳴る (読み取りスレッドの列に並ばない)。例外は「離して」のビープと撮れなかったときの
//! 案内: 撮れた瞬間と撮れなかったことはモジュールの途中経過 (0x21 /
//! `01 11`・`01 09`) でしか分からないので、端末が鳴らす (2026-10-07 実機)。撮り直しは待たず、
//! 案内は 1 回の命令で多くて 1 回 (`alc_hub_core::vein::send_and_await_final`、2026-12-13)。
//!
//! FC-1200 の [`crate::rs232`] とは別物 (あちらは UART1 固定で FC-1200 の
//! 行解析を持つ)。UART を開く十数行は共通化していない — rs232 の経路を
//! 触らないため。

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use esp_idf_svc::hal::{
    delay::TickType,
    gpio::{AnyIOPin, InputPin, OutputPin},
    uart::{config::Config as UartConfig, Uart, UartDriver},
    units::Hertz,
};

use alc_hub_core::vein::{
    self as proto, CancelOutcome, IdentifyGate, Port, Timeouts, VeinError, VeinVoice,
};

use crate::speaker::Sound;

/// UART を開く速度 (115200bps 8N1)。モジュールの工場出荷は 57600 (Waveshare Wiki / vein-base README) で、
/// 起動時に [`proto::bring_up_baud`] が探して 115200 へ切り替える (モジュールが覚える)
pub const BAUD: u32 = proto::BAUD_FAST;

/// console から読み取りスレッドへの依頼
enum Request {
    /// `VEIN CAPTURE`
    Capture,
    /// `VEIN FINGER?`
    Finger,
    /// `VEIN TEST …` (試験用。指の見張りと同じ UART なので同じ列で直列に捌く)
    Test(proto::TestCommand),
    /// 本番の口 (同じく直列。`SYNC WRITE` のデータは Debug に出ない型)
    Run(proto::Command),
}

/// console から読み取りスレッドと再生スレッドへの口。clone して配る
#[derive(Clone)]
pub struct Link {
    capture_tx: Sender<Request>,
    /// 再生スレッドの送信口。音は UART より後に立つので、立ったら
    /// [`Link::set_speaker`] で入れる (初期化に失敗したら空のまま)
    speaker: Arc<OnceLock<Sender<Sound>>>,
    /// 照合の状態と `VEIN CANCEL` の印 (読み取りスレッドの [`UartPort`] と共有)
    gate: Arc<IdentifyGate>,
    /// 依頼 (撮影・登録・照合・同期の書き込み等) を処理している間 `true`
    busy: Arc<AtomicBool>,
}

/// 生きている間 [`Link::is_busy`] を `true` にする (どの抜け方でも戻す)
struct Busy<'a>(&'a AtomicBool);

impl<'a> Busy<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Link {
    /// 依頼を処理している最中か (待機中の指の見張りは含まない)。自分での再起動を避けるのに使う
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// `VEIN CANCEL`。照合中なら印を立てるだけで何も出さない (照合が `ERR VEIN CANCELED` /
    /// `EVT VEIN AUTO ERR CANCELED` で返す)。照合が無ければ `VEIN CANCELED IDLE` を返し、印は立てない
    pub fn cancel(&self) {
        match self.gate.cancel() {
            CancelOutcome::Requested | CancelOutcome::AlreadyRequested => {}
            CancelOutcome::Idle => println!("{}", proto::CANCEL_IDLE_LINE),
        }
    }

    /// `VEIN CAPTURE`。結果は読み取りスレッドが後から 1 行で出す。
    /// 続けて届いた分は順番に読む (同時には読まない)
    pub fn capture(&self) {
        if self.capture_tx.send(Request::Capture).is_err() {
            // 読み取りスレッドが居ない = モジュールへ届かない
            println!("{}", proto::err_line(VeinError::NoModule));
        }
    }

    /// `VEIN FINGER?`。指の有無を 1 回問い合わせる。結果は読み取りスレッドが後から 1 行で出す
    pub fn finger_query(&self) {
        if self.capture_tx.send(Request::Finger).is_err() {
            println!("{}", proto::err_line(VeinError::NoModule));
        }
    }

    /// `VEIN TEST …`。結果は読み取りスレッドが後から 1 行で出す
    pub fn test(&self, cmd: proto::TestCommand) {
        if self.capture_tx.send(Request::Test(cmd)).is_err() {
            println!("{}", proto::err_line(VeinError::NoModule));
        }
    }

    /// 本番の口 (`VEIN ENROLL` / `VEIN IDENTIFY` / `VEIN SYNC …`)。結果は読み取りスレッドが後から出す
    pub fn run(&self, cmd: proto::Command) {
        if self.capture_tx.send(Request::Run(cmd)).is_err() {
            println!("{}", proto::err_line(VeinError::NoModule));
        }
    }

    /// `VEIN SAY <x>`。登録完了 (`ENROLLED`) は既存の「登録完了しました」
    pub fn say(&self, voice: VeinVoice) {
        let sound = match voice {
            VeinVoice::Place => Sound::VeinPlace,
            VeinVoice::Again => Sound::VeinAgain,
            VeinVoice::Enrolled => Sound::Registered,
            VeinVoice::Failed => Sound::VeinFailed,
        };
        match self.speaker.get().map(|tx| tx.send(sound)) {
            Some(Ok(())) => println!("{}", proto::say_ok_line(voice)),
            // 起動時にスピーカーの初期化に失敗した (`EVT SPEAKER_NG` が出ている)
            _ => println!("ERR VEIN NO_SPEAKER"),
        }
    }

    /// 再生スレッドが立ったら入れる (2 回目以降は無視)
    pub fn set_speaker(&self, tx: Sender<Sound>) {
        let _ = self.speaker.set(tx);
    }
}

/// UART を [`Port`] に見せる。`VEIN CANCEL` の印も持つ
struct UartPort(UartDriver<'static>, Arc<IdentifyGate>);

impl Port for UartPort {
    fn send(&mut self, bytes: &[u8]) -> bool {
        // uart_write_bytes は TX バッファへ全部入れるまで戻らない
        matches!(self.0.write(bytes), Ok(n) if n == bytes.len())
    }

    fn discard_input(&mut self) {
        let _ = self.0.clear_rx();
    }

    fn recv(&mut self, buf: &mut [u8], timeout_ms: u32) -> usize {
        self.0
            .read(buf, TickType::new_millis(u64::from(timeout_ms)).ticks())
            .unwrap_or(0)
    }

    fn pause(&mut self, ms: u32) {
        std::thread::sleep(Duration::from_millis(u64::from(ms)));
    }

    fn set_baud(&mut self, bps: u32) {
        if let Err(e) = self.0.change_baudrate(Hertz(bps)) {
            log::warn!("vein: UART の速度を {bps} にできない: {e:?}");
        }
    }

    fn canceled(&self) -> bool {
        self.1.is_canceled()
    }
}

/// UART を開いて読み取りスレッドを立てる。ピンは呼び出し側 (main.rs) が
/// 1 か所で決める (基盤が未発注で変わりうるため)
pub fn start(
    uart: impl Uart + 'static,
    tx_pin: impl OutputPin + 'static,
    rx_pin: impl InputPin + 'static,
) -> Result<Link> {
    let cfg = UartConfig::new().baudrate(Hertz(BAUD));
    let driver = UartDriver::new(
        uart,
        tx_pin,
        rx_pin,
        Option::<AnyIOPin>::None,
        Option::<AnyIOPin>::None,
        &cfg,
    )?;
    let (capture_tx, capture_rx) = mpsc::channel::<Request>();
    // 再生スレッドの送信口。読み取りスレッドも「離して」のビープに使う
    let speaker: Arc<OnceLock<Sender<Sound>>> = Arc::new(OnceLock::new());
    let beeper = Arc::clone(&speaker);
    let gate = Arc::new(IdentifyGate::default());
    let port_gate = Arc::clone(&gate);
    let busy = Arc::new(AtomicBool::new(false));
    let busy_flag = Arc::clone(&busy);

    // NVS も flash も触らないので PSRAM スタックでよい。登録データ (最大 8KB) と
    // 復号した記録・16 進の行はヒープに置く。スタックは 32KB: 取り出し
    // (extract_chara) が AES (ソフト実装) の鍵展開と復号の作業領域、LZMA の層が
    // 付いていればその復号器、取り出した特徴量 (0x448 × 2 の写し) をスタックに置く。
    // 8KB では UART の手順の分と合わせて余裕が無い。PSRAM なので内部 RAM は減らない
    crate::task::name_next_psram(c"vein", 32 * 1024);
    std::thread::Builder::new()
        .name("vein".into())
        .stack_size(32 * 1024)
        .spawn(move || {
            let mut port = UartPort(driver, port_gate);
            // 端末の側の今の速度 (`VEIN TEST BAUD` で替わる)
            let (mut baud, up) = proto::bring_up_baud(&mut port, &Timeouts::DEFAULT);
            match up {
                proto::BaudUp::Fast => log::info!("vein: UART {baud}bps"),
                proto::BaudUp::Switched(from) => {
                    log::info!("vein: UART を {from} から {baud}bps へ切り替えた");
                    alc_hub_common::evtlog::emit(&format!("EVT VEIN BAUD {baud} FROM {from}"));
                }
                proto::BaudUp::Kept(now, e) => {
                    log::warn!("vein: UART を切り替えられず {now}bps のまま: {e:?}");
                    alc_hub_common::evtlog::emit(&format!("EVT VEIN BAUD {baud} KEPT {}", e.reason()));
                }
                // 答えないのは今までどおり (各命令が `ERR VEIN NO_MODULE` を返す)
                proto::BaudUp::NoModule => log::warn!("vein: どの速度でもモジュールが答えない"),
            }
            let mut watch = proto::FingerWatch::new();
            // 非対応と分かったら見張りをやめる (`VEIN FINGER?` と読み取りは受け続ける)
            let mut watching = true;
            let mut was_failing = false;
            // `VEIN SYNC WRITE` で組み立て中の登録データ (ヒープ。最大 8KB、`STUDY` 付きは 16KB。
            // 1KB を超える確保は SPIRAM_USE_MALLOC で PSRAM 側へ行く)
            let mut assembling: Option<proto::TemplateAssembler> = None;
            // `VEIN TEST RAWQ` でためたバイト列。次の `VEIN TEST RAW` がまとめて流す
            let mut raw_queue = proto::RawQueue::default();
            // `VEIN TEST RAWGAP` で決めた、ためた枠の間の間隔 (ms)
            let mut raw_gap = 0u32;
            // `VEIN AUTO` (待機中の自動の照合)。再起動で OFF に戻る (局所変数)。時刻はスレッドの起動から
            let started = std::time::Instant::now();
            let now_ms = || started.elapsed().as_millis() as u64;
            let mut auto = proto::AutoIdentify::default();
            loop {
                // `from_auto`: 画面の依頼ではなく、見張りが指を見て合成した照合 (結果の行を `EVT VEIN AUTO …` にする)
                let (req, from_auto) = match capture_rx
                    .recv_timeout(Duration::from_millis(u64::from(watch.interval_ms())))
                {
                    Ok(req) => (req, false),
                    Err(RecvTimeoutError::Timeout) => {
                        let mut fired = None;
                        // 依頼が無い回だけ問い合わせる
                        if watching {
                            match watch.poll(&mut port, &Timeouts::DEFAULT) {
                                proto::WatchPoll::Idle => {}
                                proto::WatchPoll::Finger => {
                                    alc_hub_common::evtlog::emit("EVT VEIN FINGER");
                                    // 有効なら画面との往復を挟まずに素の IDENTIFY を走らせる (下の Run 経路へ流す)
                                    fired = auto.on_finger(now_ms());
                                }
                                proto::WatchPoll::Unsupported => {
                                    watching = false;
                                    log::warn!(
                                        "vein: 指の状態コマンドが非対応 (01 10)。見張りをやめる"
                                    );
                                    alc_hub_common::evtlog::emit("EVT VEIN FINGER UNSUPPORTED");
                                }
                            }
                            // ログは状態が変わったときだけ
                            if watch.is_failing() != was_failing {
                                was_failing = watch.is_failing();
                                if was_failing {
                                    log::warn!("vein: 指の問い合わせが続けて失敗。間隔を延ばす");
                                } else {
                                    log::info!("vein: 指の問い合わせが戻った");
                                }
                            }
                        }
                        match fired {
                            Some(cmd) => (Request::Run(cmd), true),
                            None => continue,
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let _busy = Busy::new(&busy_flag);
                if !from_auto {
                    // `VEIN AUTO` は状態を替えるだけ (UART に触れない)。ほかの `VEIN …` 命令は画面が自分で
                    // 操作を始めたので OFF に戻す
                    if let Request::Run(proto::Command::Auto(secs)) = req {
                        auto.set(secs, now_ms());
                        emit_whole_line(&proto::auto_ok_line(secs));
                        continue;
                    }
                    auto.on_other_command();
                }
                if let Request::Finger = req {
                    let line = match proto::connect(&mut port, &Timeouts::DEFAULT) {
                        Ok(()) => {
                            proto::finger_line(proto::finger_state(&mut port, &Timeouts::DEFAULT))
                        }
                        Err(e) => proto::err_line(e),
                    };
                    emit_whole_line(&line);
                    continue;
                }
                // `EVT VEIN PLACE <n> <合計>` の合計 = この登録で撮る本数 (`VEIN ENROLL <id> <本数>`)
                let place_total = match &req {
                    Request::Run(proto::Command::Enroll(_, n)) => *n,
                    _ => proto::ENROLL_PLACEMENTS,
                };
                let mut on_prompt = |p: proto::Prompt| {
                    // 「離して」はビープ + 「指を離してください」、撮り直しは「指を離して、置き直してください」、
                    // 登録の置き直しは「もう一度置いてください」。
                    // どれもモジュールの途中経過 (置き直しは指が離れたこと) でしか分からないので端末が鳴らす
                    let sound = match p {
                        proto::Prompt::Release => {
                            // 「離して」を鳴らした時刻をログに残す (照合の結果からピまでの秒数を実測するため。生体データなし)
                            alc_hub_common::evtlog::emit("EVT VEIN RELEASE");
                            Some(Sound::VeinRelease)
                        }
                        proto::Prompt::Retry(code) => {
                            // 撮れなかった (撮り直しは待たず、この後に ERR VEIN RC=<理由> が続く)。画面が案内に使う。
                            // 理由コード (11 = 静脈が写らない / 09 = 同じ指でない) も載せる — 毎回撮れない
                            // ときの切り分けに要る (生体データではない)
                            alc_hub_common::evtlog::emit(&format!("EVT VEIN AGAIN {code:02X}"));
                            // 静脈が写らない (明るさが外れた) は置き方で直るので「配置を確認してください」
                            Some(if code == proto::XG_ERR_NO_VEIN {
                                Sound::VeinCheckPlacement
                            } else {
                                Sound::VeinRetry
                            })
                        }
                        proto::Prompt::Replace(n) => {
                            // 画面が文言と進み具合に使う (生体データなし)
                            // 合計も名乗る (画面の「n/合計」を、ファームの本数と食い違わせない)
                            alc_hub_common::evtlog::emit(&format!("EVT VEIN PLACE {n} {place_total}"));
                            Some(Sound::VeinAgain)
                        }
                        proto::Prompt::Place => None,
                    };
                    if let (Some(s), Some(tx)) = (sound, beeper.get()) {
                        let _ = tx.send(s);
                    }
                };
                if let Request::Test(cmd) = req {
                    let t = &Timeouts::DEFAULT;
                    // 生画像 (IMAGE) は何十行にもなるので、どの試験も行の列で返す
                    let one = |line: String| vec![line];
                    let lines = match cmd {
                        proto::TestCommand::Enroll(id) => proto::test_enroll(&mut port, t, id, &mut on_prompt)
                            .map(|()| one(proto::test_enrolled_line(id))),
                        proto::TestCommand::Verify(id) => proto::test_verify(&mut port, t, id, &mut on_prompt)
                            .map(|data| one(proto::test_verify_line(id, &data))),
                        proto::TestCommand::Clear(id) => {
                            proto::clear(&mut port, t, id).map(|()| one(proto::test_cleared_line(id)))
                        }
                        proto::TestCommand::Capacity => proto::test_capacity(&mut port, t)
                            .map(|(users, max)| one(proto::test_capacity_line(users, max))),
                        proto::TestCommand::SysInfo => {
                            proto::test_sysinfo(&mut port, t).map(|data| one(proto::test_sysinfo_line(&data)))
                        }
                        proto::TestCommand::Debug => proto::test_debug(&mut port, t),
                        proto::TestCommand::Read(id) => proto::test_read(&mut port, t, id),
                        proto::TestCommand::Image => proto::test_image(&mut port, t, &mut on_prompt)
                            .map(|(w, h, img)| proto::image_lines(w, h, &img)),
                        proto::TestCommand::Raw { wait_ms, bytes } => {
                            proto::test_raw(&mut port, t, wait_ms, &raw_queue.take_with(&bytes), raw_gap)
                                .map(|rx| one(proto::test_raw_line(&rx)))
                        }
                        // UART には触れない (ためるだけ)
                        proto::TestCommand::RawGap(ms) => {
                            raw_gap = ms;
                            Ok(one(proto::raw_gap_line(ms)))
                        }
                        proto::TestCommand::Baud(idx) => match proto::switch_baud(&mut port, t, idx, baud) {
                            Ok(new) => {
                                baud = new;
                                Ok(one(proto::test_baud_line(new)))
                            }
                            Err(e) => {
                                baud = proto::find_baud(&mut port, t, baud).unwrap_or(baud);
                                Err(e)
                            }
                        },
                        proto::TestCommand::RawQueue(bytes) => Ok(one(
                            raw_queue.push(&bytes).map(proto::raw_queue_line).unwrap_or_else(|e| e),
                        )),
                    }
                    .unwrap_or_else(|e| one(proto::err_line(e)));
                    for line in &lines {
                        emit_whole_line(line);
                    }
                    // モジュール側の状態が変わったので、接続し直して「無い」を見るまで見張りは出さない
                    watch.after_capture();
                    continue;
                }
                if let Request::Run(cmd) = req {
                    // SYNC WRITE の途中の塊だけは UART に触れない。ほかはモジュールの状態が変わりうる
                    let touches = !matches!(cmd, proto::Command::SyncWrite(proto::WriteCommand::Chunk { .. }));
                    // 照合 (自動の照合も) の間だけ `VEIN CANCEL` を受ける。始めるたびに前の印を下ろす
                    let cancelable = proto::is_cancelable(&cmd);
                    if cancelable {
                        port.1.begin();
                    }
                    // 行は 1 行ずつ 1 回の write で出す (VEIN RECORD は 1 行 2 千文字を超える)。
                    // 受けたデータ・読んだ記録はここから先ログに出さない
                    // KEEP LATE は結果の行を後ろの撮影より先に出す (run_each が出せた順に渡す)
                    // 自動の照合の結果は `VEIN ` → `EVT VEIN AUTO ` に書き換えて出す (画面の要求の応答と取り違えないため)
                    proto::run_each(cmd, &mut assembling, &mut port, &Timeouts::DEFAULT, &mut on_prompt, &mut |line| {
                        if from_auto {
                            emit_whole_line(&proto::auto_line(&line))
                        } else {
                            emit_whole_line(&line)
                        }
                    });
                    if cancelable {
                        port.1.end();
                    }
                    if touches {
                        watch.after_capture();
                    }
                    continue;
                }
                // 登録データ (1:N のテンプレート) から 0xBDBD の特徴量 1 件を取り出して送る
                let got = proto::capture(&mut port, &Timeouts::DEFAULT, &mut on_prompt)
                    .and_then(|enroll| {
                        log::info!("vein: 登録データ {} バイト", enroll.len());
                        proto::extract_chara(&enroll)
                    });
                let line = match got {
                    Ok(chara) => {
                        log::info!("vein: 特徴量 {} バイト", chara.len());
                        proto::chara_line(&chara)
                    }
                    Err(e) => {
                        log::warn!("vein: 読み取り失敗 {e:?}");
                        proto::err_line(e)
                    }
                };
                emit_whole_line(&line);
                // 撮った直後の同じ指で次の合図が出ないよう、離れるまで待つ (接続も張り直す)
                watch.after_capture();
            }
        })?;
    Ok(Link {
        capture_tx,
        speaker,
        gate,
        busy,
    })
}

/// 行頭から 1 行を **1 回の write で**出す。
///
/// `VEIN CHARA` / `VEIN RECORD` は 2 千文字を超える (0x448 バイト = 2192 文字)。`println!` だと Rust の stdout
/// (LineWriter、1KB) が「前置き」「本文」「改行」を別々の write に分けることが
/// あり、その間に ESP-IDF のログ (C 側、同じ USB Serial/JTAG) が割り込むと
/// 行が割れる。VFS の write は 1 回の呼び出しの間ロックを持つので、1 本に
/// まとめれば割り込まれない。行頭の改行は [`alc_hub_common::hostout`] と同じ理由
fn emit_whole_line(line: &str) {
    let mut buf = String::with_capacity(line.len() + 2);
    buf.push('\n');
    buf.push_str(line);
    buf.push('\n');
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(buf.as_bytes());
    let _ = out.flush();
}
