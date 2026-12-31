//! 行指向ホストコンソールの**共通部** (USB Serial/JTAG)。
//!
//! 同じ行プロトコルを話す口が 3 つある (CoreS3 の [`crate::host_link`]、
//! AtomS3 印刷ブリッジ、NFC タイムカード端末) ため、機種に依らない部分を
//! ここへ寄せてある。**新しい機種のコンソールを丸写しで作らないこと**
//! — とくに `AUTH SET` (device credential を NVS へ書く口) が機種ごとに
//! 散ると、provisioning の挙動が機種ごとに割れる。
//!
//! 提供するもの:
//!
//! | | 内容 |
//! |---|---|
//! | [`install_usb_serial_jtag`] | USB Serial/JTAG ドライバの VFS 接続 (stdin をブロッキング読みにする) |
//! | [`install_usb_serial_jtag_rx`] / [`spawn_reader_rx`] | 同上の、受信リングの大きさを選べる版 (シリアル OTA を受ける機種が 8192 を渡す) |
//! | [`take_line`] | 受信バッファから 1 行を切り出す (改行待ち + ゴミ捨て) |
//! | [`spawn_reader`] | stdin を読んで行ごとにコールバックを呼ぶスレッド (`OTA SERIAL` の後は生バイトを OTA へ渡す) |
//! | [`spawn_reader_improv`] | 同上 + 行に混じる Improv フレーム (Wi-Fi 設定) も受ける (CoreS3 と Wi-Fi 機) |
//! | [`handle_wifi_cfg`] | `CFG GET` / `CFG SET` / `WIFI TEST` / `WIFI SCAN` (CoreS3 と Wi-Fi 機) |
//! | [`feed_serial_ota`] | `OTA SERIAL` の後の生バイトを OTA へ渡す (reader が行を切り出す前に呼ぶ) |
//! | [`start_common`] | 機種固有の分岐を持たない機の入口 (上記の共通分だけを連結する) |
//! | [`handle_common`] | 機種に依らないコマンド (PING / DEVICE / HEAP / LOG / AUTH / WS) |
//! | [`handle_ota_serial`] | `OTA SERIAL` / `OTA CONFIRM` (シリアル OTA。確定待ちを見張る機だけが呼ぶ) |
//! | [`handle_omron`] | `OMRON BP ON\|OFF` / `OMRON STATUS` (BLE 血圧計を積む機だけが呼ぶ) |
//! | [`handle_ota_lan_guarded`] | LAN 専用機の `OTA <url>` (リンクアップ前を弾く) |
//!
//! 解析そのものは `alc_hub_core::protocol::parse_line` (純粋・テスト済み) が持つ。
//! ここは副作用 (NVS 保存・応答出力) だけを担当する。

use alc_hub_core::cfg::DeviceConfig;
use alc_hub_core::improv as improv_proto;
use alc_hub_core::protocol::{parse_line, HostCommand, HostKind};
use anyhow::Result;
use esp_idf_svc::hal::delay::FreeRtos;
use esp_idf_svc::sys;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};

use alc_hub_common::control::PairFlag;
use alc_hub_common::{
    settings::Settings,
    status::{now_ms, SharedStatus},
};
use alc_hub_wifi::{improv::Improv, wifi::Wifi};

/// 行としてバッファする最大長 (超えたら読み捨て — バイナリノイズ対策)
pub const MAX_LINE: usize = 512;

/// USB Serial/JTAG ドライバの受信リングの既定の大きさ [bytes]。
/// シリアル OTA を受けない機種 (atoms3-print / atoms3-nfc) はこのまま使う
pub const USB_RX_BUFFER_DEFAULT_BYTES: usize = 1024;

/// シリアル OTA (`OTA SERIAL`) を受ける機種の受信リングの大きさ [bytes]。チャンク
/// (`ota.rs` の `SERIAL_CHUNK` = 4096) の 2 倍 (Refs ippoan/alc-app#425)。
/// **[`handle_ota_serial`] を呼ぶ機種だけが渡す** (CoreS3 の [`crate::host_link`] /
/// atoms3-timecard / atoms3-alarm。[`spawn_reader_rx`] か [`install_usb_serial_jtag_rx`])。
///
/// ESP-IDF のドライバは、リングが満杯のとき受けたバイトを**黙って捨て**、ホストへの
/// 背圧も掛けない (ISR の `xRingbufferSendFromISR` の失敗を見ない)。1024 のままだと、
/// ホストが 1 チャンクを一気に書いたとき reader が少しでも遅れると溢れ、チャンクが
/// 揃わず `OTA ERR timeout` になっていた。ホストは `OTA ACK` を待ってから次を送るので、
/// リングが 1 チャンクを丸ごと受けられれば reader が遅れても溢れない (時間に頼らない)。
/// 残りの 1 チャンクぶんは、間に紛れた行のための余裕。
///
/// 実際に取れた大きさ ([`usb_rx_buffer_bytes`]) を `OTA CONFIRMED RX=<n>` と
/// `OTA READY <chunk> RX=<n>` でホストへ伝える (docs/console-protocol.md §6)。
/// **変えたらその決まりも見直すこと。**
///
/// 置き場: リングは `malloc` で取られる (`xRingbufferCreate`)。この 3 機種は PSRAM を積み
/// `CONFIG_SPIRAM_MALLOC_ALWAYSINTERNAL=1024` を超えるので PSRAM に載り、内部RAM は
/// 減らない。PSRAM の無い機種 (atoms3-print / atoms3-nfc の Lite) は内部RAM から
/// 取ることになるので、広げない
pub const USB_RX_BUFFER_SERIAL_OTA_BYTES: usize = 8192;

/// 実際に install できた受信リングの大きさ (0 = まだ / install できなかった)
static USB_RX_INSTALLED_BYTES: AtomicUsize = AtomicUsize::new(0);

/// 実際に install できた USB Serial/JTAG の受信リングの大きさ [bytes]
/// (0 = まだ install していない / できなかった)。`OTA READY` / `OTA CONFIRMED` の
/// `RX=` に載せる値 — 定数ではなく、取れた大きさを名乗る
pub fn usb_rx_buffer_bytes() -> usize {
    USB_RX_INSTALLED_BYTES.load(Ordering::Relaxed)
}

/// USB Serial/JTAG ドライバを VFS に接続し、stdin のブロッキング読み出しを
/// 可能にする (`CONFIG_ESP_CONSOLE_USB_SERIAL_JTAG=y` 前提)。受信リングは既定の
/// 大きさ ([`USB_RX_BUFFER_DEFAULT_BYTES`])。
pub fn install_usb_serial_jtag() {
    install_usb_serial_jtag_rx(USB_RX_BUFFER_DEFAULT_BYTES);
}

/// [`install_usb_serial_jtag`] の、受信リングの大きさ (`rx_bytes`) を選べる版。
/// シリアル OTA を受ける機種が [`USB_RX_BUFFER_SERIAL_OTA_BYTES`] を渡す。
///
/// 既定より大きい `rx_bytes` で確保に失敗したら、既定の大きさでやり直す
/// (コンソールを失うより、シリアル OTA だけを諦める。ホストは `RX=` を見て書かない)。
pub fn install_usb_serial_jtag_rx(rx_bytes: usize) {
    unsafe {
        let mut installed = rx_bytes;
        let mut err = usb_serial_jtag_driver_install(installed);
        if err != sys::ESP_OK && installed > USB_RX_BUFFER_DEFAULT_BYTES {
            log::warn!(
                "console: 受信リング {installed} B で install 失敗 (err={err})。既定でやり直す"
            );
            installed = USB_RX_BUFFER_DEFAULT_BYTES;
            err = usb_serial_jtag_driver_install(installed);
        }
        if err == sys::ESP_OK {
            USB_RX_INSTALLED_BYTES.store(installed, Ordering::Relaxed);
        } else {
            log::warn!("console: USB Serial/JTAG ドライバを install できません (err={err})");
        }
        sys::esp_vfs_usb_serial_jtag_use_driver();
        // 受信は無変換にする。既定の CR→LF 変換は Improv のバイナリフレーム中の
        // 0x0D (13 文字のパスワード長など) を書き換え、チェックサム不一致で黙って
        // 捨てさせていた。テキスト行は take_line が CR/LF どちらでも切る
        sys::esp_vfs_dev_usb_serial_jtag_set_rx_line_endings(
            sys::esp_line_endings_t_ESP_LINE_ENDINGS_LF,
        );
    }
}

/// 受信リング `rx_bytes` で USB Serial/JTAG ドライバを install する (送信側は 1024 のまま)
unsafe fn usb_serial_jtag_driver_install(rx_bytes: usize) -> sys::esp_err_t {
    let mut cfg = sys::usb_serial_jtag_driver_config_t {
        tx_buffer_size: 1024,
        rx_buffer_size: rx_bytes as u32,
    };
    sys::usb_serial_jtag_driver_install(&mut cfg)
}

/// 受信バッファの先頭から 1 行 (CR か LF まで) を取り出す。改行がまだ来て
/// いなければ `None`。改行の来ないゴミが [`MAX_LINE`] を超えたら捨てる。
pub fn take_line(acc: &mut Vec<u8>) -> Option<String> {
    let pos = acc.iter().position(|&b| b == b'\n' || b == b'\r')?;
    let line_bytes: Vec<u8> = acc.drain(..=pos).collect();
    Some(
        String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1])
            .trim()
            .to_string(),
    )
}

/// 改行の来ないゴミを捨てる (行が取れなかったときに呼ぶ)
pub fn discard_overlong(acc: &mut Vec<u8>) {
    if acc.len() > MAX_LINE {
        acc.clear();
    }
}

/// シリアル OTA の受信中 (`raw` が `Some`) なら、`acc` の先頭から受け取れるだけ
/// 生のまま OTA へ渡す (Refs #279)。reader ([`spawn_reader`] と CoreS3 の
/// [`crate::host_link`]) が、行 (や Improv フレーム) を切り出す**前に**毎回呼ぶ。
///
/// 戻り値が `true` なら**まだ受信中** — `acc` は使い切ってあるので、呼び出し側は
/// 何も解釈せずに続きのバイトを待つ。`false` なら生バイトの受信は無い / 終わった
/// (`raw` は `None` に戻してある) ので、`acc` の残りを行として読む。
///
/// OTA が失敗・時間切れで終わっていたら (書き込みスレッドが `OTA ERR …` を出し済み)、
/// 次に届いたバイトから行として読む — 送り手が止まっても reader は固まらない
pub fn feed_serial_ota(raw: &mut Option<crate::ota::SerialSink>, acc: &mut Vec<u8>) -> bool {
    let Some(sink) = raw.as_mut() else {
        return false;
    };
    if !sink.aborted() {
        let used = sink.feed(acc);
        acc.drain(..used);
        if !sink.received_all() && !sink.aborted() {
            return true;
        }
    }
    *raw = None;
    false
}

/// stdin を読み、完成した行ごとに `on_line` を呼ぶスレッドを起動する。
/// Improv (バイナリフレーム) を混在させる CoreS3 は本関数を使わず
/// [`crate::host_link`] が自前で振り分ける (生バイトの受け渡しは同じ
/// [`feed_serial_ota`] を呼ぶ)。
///
/// **シリアル OTA (Refs #279)**: `on_line` が `OTA SERIAL` を受け入れると
/// ([`crate::ota::serial_begin`])、続く `size` バイトは行に分けず
/// [`crate::ota::SerialSink`] へそのまま渡す。受け切るか OTA が失敗で終わったら
/// 行モードへ戻る。コマンドの処理はこのスレッドの上で走るので、受け口は
/// `on_line` が戻った時点で必ず置かれている (ホストが `OTA READY` を見て
/// 送り始めたバイトを行として読むことはない)
///
/// スタックは**内部RAM から取る** (`name_next`)。`AUTH SET` 等で NVS へ書く
/// ため、PSRAM スタックにすると flash 書き込み中のキャッシュ無効で落ちる
/// (`alc_hub_common::task::name_next_psram` の doc 参照)。
pub fn spawn_reader(
    name: &'static core::ffi::CStr,
    stack_size: usize,
    on_line: impl FnMut(&str) + Send + 'static,
) -> Result<()> {
    spawn_reader_rx(name, stack_size, USB_RX_BUFFER_DEFAULT_BYTES, on_line)
}

/// [`spawn_reader`] の、USB の受信リングの大きさ (`rx_bytes`) を選べる版。
/// シリアル OTA を受ける機種 ([`handle_ota_serial`] を呼ぶ機種) が
/// [`USB_RX_BUFFER_SERIAL_OTA_BYTES`] を渡す ([`install_usb_serial_jtag_rx`])
pub fn spawn_reader_rx(
    name: &'static core::ffi::CStr,
    stack_size: usize,
    rx_bytes: usize,
    on_line: impl FnMut(&str) + Send + 'static,
) -> Result<()> {
    spawn_loop(name, stack_size, rx_bytes, Frames::Text, on_line)
}

/// [`spawn_reader_rx`] の、行に混じる Improv のバイナリフレームも受ける版
/// (Wi-Fi を持つ機と CoreS3 の [`crate::host_link`])。受信リングはシリアル OTA 用の
/// 広い方。`improv` が `None` (Wi-Fi を起こさないビルド、#217) ならフレームは読み捨て、
/// `EVT IMPROV_UNAVAILABLE lan` を最初の 1 回だけ出す
pub fn spawn_reader_improv(
    name: &'static core::ffi::CStr,
    stack_size: usize,
    improv: Option<Improv>,
    on_line: impl FnMut(&str) + Send + 'static,
) -> Result<()> {
    let frames = Frames::Improv {
        handler: improv,
        unavailable_sent: false,
    };
    spawn_loop(name, stack_size, USB_RX_BUFFER_SERIAL_OTA_BYTES, frames, on_line)
}

/// 行のほかに受けるバイナリフレーム
enum Frames {
    /// 行だけ
    Text,
    Improv {
        handler: Option<Improv>,
        unavailable_sent: bool,
    },
}

impl Frames {
    /// バッファ先頭の Improv フレームを捌く。true = 先頭はフレームの途中で、続きを待つ
    fn drain(&mut self, acc: &mut Vec<u8>) -> bool {
        let Self::Improv {
            handler,
            unavailable_sent,
        } = self
        else {
            return false;
        };
        while !acc.is_empty() {
            match improv_proto::try_parse(acc) {
                improv_proto::Frame::Packet {
                    ptype,
                    data,
                    consumed,
                } => {
                    match handler {
                        Some(improv) => improv.handle_packet(ptype, &data),
                        None if !*unavailable_sent => {
                            *unavailable_sent = true;
                            alc_hub_common::evtlog::emit("EVT IMPROV_UNAVAILABLE lan");
                        }
                        None => {}
                    }
                    acc.drain(..consumed);
                }
                improv_proto::Frame::Corrupt { consumed } => {
                    acc.drain(..consumed);
                }
                improv_proto::Frame::NeedMore => return true,
                improv_proto::Frame::NotImprov => return false,
            }
        }
        false
    }
}

/// 読み出しスレッドの本体 ([`spawn_reader_rx`] と [`spawn_reader_improv`] の共通)
fn spawn_loop(
    name: &'static core::ffi::CStr,
    stack_size: usize,
    rx_bytes: usize,
    mut frames: Frames,
    mut on_line: impl FnMut(&str) + Send + 'static,
) -> Result<()> {
    install_usb_serial_jtag_rx(rx_bytes);
    crate::task::name_next(name);
    std::thread::Builder::new()
        .name(name.to_string_lossy().into_owned())
        .stack_size(stack_size)
        .spawn(move || {
            let mut chunk = [0u8; 64];
            let mut acc: Vec<u8> = Vec::new();
            // シリアル OTA の生バイトの受け口 (受信中だけ Some)
            let mut raw: Option<crate::ota::SerialSink> = None;
            loop {
                match std::io::stdin().lock().read(&mut chunk) {
                    Ok(0) => FreeRtos::delay_ms(20),
                    Ok(n) => {
                        acc.extend_from_slice(&chunk[..n]);
                        loop {
                            if feed_serial_ota(&mut raw, &mut acc) {
                                break; // 続きのバイトを待つ
                            }
                            // シリアル OTA の生バイトより**後**に見る (イメージの中身が
                            // Improv の印に当たりうる、Refs ippoan/alc-app#403)
                            if frames.drain(&mut acc) {
                                break;
                            }
                            match take_line(&mut acc) {
                                Some(line) => {
                                    // 応答を必ず行頭から出す (#268)。ここに置けば
                                    // 個々の `println!` を書き換えずに 4 機種
                                    // (alarm / print / timecard / bp-station) を覆える
                                    alc_hub_common::hostout::begin_line();
                                    on_line(&line);
                                    raw = crate::ota::take_serial_sink();
                                }
                                None => {
                                    discard_overlong(&mut acc);
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => FreeRtos::delay_ms(100),
                }
            }
        })?;
    Ok(())
}

/// `AUTH SIGNBP` が hub-ble の初回スキャンを待つ上限 (Refs #269)。
///
/// 待つのは**起動直後の窓だけ** — `bp_read` は hub-ble のループの先頭で
/// 一度立てば以後ずっと true なので、2 回目以降の問い合わせは待たずに返る。
/// ホスト (PWA) は `port.open()` でチップをリセットするため、問い合わせは
/// ほぼ毎回この窓に当たる。
///
/// **BLE を起こさない機は 1 ミリ秒も待たない** — `bp_report` が
/// `ble_running=false` を見て即 `Ready { bonded: false }` を返す
/// (警告デバイス / 印刷ブリッジ / AtomS3 Lite build / `OMRON BP OFF`)。
///
/// 値の根拠: hub-ble のスキャン 1 周 (`SCAN_DURATION_MS` = 5 秒) + 余裕 1 秒。
/// **有限にすること**が要点で、超えたら `ERR AUTH: bp not ready` を返して
/// ホストへ返事を渡す (ホスト側の `AUTH SIGNBP` は 10 秒で切り上げるので、
/// こちらが黙って待ち続けると向こうのタイムアウトに食われる)。
const BP_READY_WAIT_MS: u32 = 6_000;

/// [`BP_READY_WAIT_MS`] を待つあいだの再読み間隔。
const BP_READY_POLL_MS: u32 = 100;

/// 血圧計のボンド状態が読めるようになるのを、上限付きで待つ (Refs #269)。
///
/// 待っても読めなければ [`alc_hub_core::device::BpReport::NotReady`] を返す
/// (呼び出し側が `ERR AUTH: bp not ready` を出す)。**窓を無限にしないこと** —
/// ホストが再試行しないと血圧を永久に測らない端末になる。
fn wait_bp_report(status: &SharedStatus) -> alc_hub_core::device::BpReport {
    let mut waited = 0;
    loop {
        // ★ **読めていれば 1 ミリ秒も待たない** — 判定が先、`delay_ms` は後。
        // 2 回目以降の `AUTH SIGNBP` (`bp_read` が既に true) と、BLE を
        // 起こさない機 (`ble_running` が false) はここで即座に返る。待たせると
        // 測定台の起動が毎回 6 秒重くなる
        let report = alc_hub_common::status::bp_report(status);
        if report != alc_hub_core::device::BpReport::NotReady || waited >= BP_READY_WAIT_MS {
            return report;
        }
        // 一度読めた後の `NotReady` は、BLE ループの拍が古い (止まっている) とき
        // だけ。待っても変わらないので、止まっている間の問い合わせを毎回 6 秒
        // 待たせない (Refs ippoan/alc-app#401)。待つのは起動直後の窓だけのまま
        if status.lock().map(|st| st.bp_read).unwrap_or(false) {
            return report;
        }
        FreeRtos::delay_ms(BP_READY_POLL_MS);
        waited += BP_READY_POLL_MS;
    }
}

/// 機種に依らないコマンドを処理する。
///
/// 戻り値は **処理しなかったコマンド** — `Some(command)` が返ったら
/// 呼び出し側が機種固有として捌く (捌けなければ `ERR UNSUPPORTED`)。
/// 「処理したら None」なので `if let Some(cmd) = handle_common(..)` の形で書ける。
///
/// ここに入れるのは「どの機種でも同じ応答であるべきもの」だけ:
/// 疎通 (`PING`) / 診断 (`HEAP` / `HEAP DUMP` / `LOG DUMP`) /
/// device credential (`AUTH *`) / WS 常時接続 (`WS URL` / `WS STATUS`) /
/// 機種の名乗り (`DEVICE`)。
///
/// `STATUS` は機種ごとに項目が違うので**含めない**。`OTA` も、LAN 専用機は
/// リンクアップを待つ必要がある一方で Wi-Fi 機はそうでないため含めない
/// ([`handle_ota_lan_guarded`] 参照)。
///
/// `flavor` は同じく呼び出し元が決めたビルド種別の語 (`timecard-station`・
/// `cores3-wifi` 等、Refs #279)。`DEVICE` の末尾に ` FLAVOR=<flavor>` で出し、
/// シリアル OTA のホストはこれで流し込むイメージを選ぶ。
///
/// `kind` は呼び出し元 (機種ごとの `console.rs` / [`start_common`]) が渡す
/// 自分の機種。`DEVICE` の名乗りと `AUTH TICKET` の可否
/// ([`HostKind::claim_ticket`]) の両方をここから引く — この券は
/// USB で繋がった**運行者 PWA ブラウザ**への受け渡しが前提 (host_link.rs =
/// CoreS3 のみ) なので、それ以外の機種は `ERR AUTH TICKET: unsupported` を
/// 返す (VoiceS3R は元々ネットワーク自体を持たない)。
#[must_use]
pub fn handle_common(
    command: HostCommand,
    status: &SharedStatus,
    settings: &Settings,
    kind: HostKind,
    flavor: &'static str,
) -> Option<HostCommand> {
    match command {
        HostCommand::Ping => println!("PONG"),
        HostCommand::Thermo { enabled } => {
            if let Ok(mut st) = status.lock() {
                st.thermo_paused = !enabled;
            }
            println!("OK THERMO={}", u8::from(enabled));
        }
        HostCommand::ThermoStatus => {
            let paused = status.lock().map(|st| st.thermo_paused).unwrap_or(false);
            println!("THERMO={}", u8::from(!paused));
        }
        HostCommand::BlePing => {
            let line = status
                .lock()
                .map(|st| {
                    alc_hub_core::device::ble_pong_line(
                        st.ble_running,
                        st.ble_stage,
                        st.ble_stage_ms
                            .map(|t| alc_hub_common::status::now_ms().saturating_sub(t)),
                    )
                })
                .unwrap_or_else(|_| "ERR BLE: 状態を読めません".to_string());
            println!("{line}");
        }
        // 機種の名乗り (Refs ippoan/alc-app#353)。ブラウザ側の機種識別は
        // これ 1 本に集約する — `STATUS` の応答は機種ごとに違うので識別には
        // 使わない。`BOARD=` (板種) は元 `STATUS` にあったが、板種は不変なので
        // 名乗りの側が筋 ([`HostKind::has_board`])。`FLAVOR=` (ビルド種別) は
        // **常に末尾** — ホストは 2 語目 (kind) を読み、残りは `KEY=` で拾う
        //
        // `CAPS=` (できること) は**`vein` か `hce` の build だけ** FLAVOR の前に足す — 他の機種の名乗りは
        // 変えない。`CANCEL` = `VEIN CANCEL` を受ける (Refs yhonda-ohishi-alc/alc-app#676)。古いファームは
        // 付かないので、ホストは無ければ CANCEL を送らない (送ると `ERR VEIN: …`)。`HCE` = `HCE VALUE` を
        // 受けて携帯に問いを送る (`hce` feature、ippoan/alc-app#1250)
        HostCommand::Device => {
            let ver = alc_hub_common::config::firmware_version_full();
            let caps = if cfg!(all(feature = "vein", feature = "hce")) {
                " CAPS=CANCEL,HCE"
            } else if cfg!(feature = "vein") {
                " CAPS=CANCEL"
            } else if cfg!(feature = "hce") {
                " CAPS=HCE"
            } else {
                ""
            };
            if kind.has_board() {
                let board = status.lock().map(|s| s.board).unwrap_or_default();
                println!(
                    "DEVICE {} VER={} BOARD={}{caps} FLAVOR={flavor}",
                    kind.label(),
                    ver,
                    board.label()
                );
            } else {
                println!("DEVICE {} VER={}{caps} FLAVOR={flavor}", kind.label(), ver);
            }
        }
        // ヒープ状態の即時応答 (定期出力 EVT HEAP と同じ計測、heap.rs 参照)
        HostCommand::Heap => {
            let s = crate::heap::stats();
            println!(
                "HEAP FREE_INT={} MIN_INT={} FREE_PSRAM={} TOTAL_INT={} TOTAL_PSRAM={}",
                s.free_int, s.min_int, s.free_psram, s.total_int, s.total_psram,
            );
        }
        // ヒープ詳細: ブロック概況 + タスク別スタック余裕 (heap.rs 参照)
        HostCommand::HeapDump => crate::heap::dump(),
        // 直近ログ: .noinit リングの現在内容 (crashlog.rs 参照)。
        // 事象の後から原因を取りに行くための口
        HostCommand::LogDump => crate::crashlog::dump(),
        // device credential の注入 (USB provisioning — ホストが auth-worker
        // /device/pair 系で取得した credential をそのまま渡す)。secret は
        // 応答に echo しない。**この口は 1 か所に保つこと**
        HostCommand::AuthSet {
            device_id,
            device_secret,
            tenant_id,
        } => match settings.set_device_credential(&device_id, &device_secret, &tenant_id) {
            Ok(()) => println!("OK AUTH SET"),
            Err(e) => {
                log::error!("console: credential 保存失敗: {e:?}");
                println!("ERR AUTH: credential の保存に失敗しました");
            }
        },
        HostCommand::AuthUnpair => match settings.clear_device_credential() {
            Ok(()) => println!("OK AUTH UNPAIR"),
            Err(e) => {
                log::error!("console: credential 破棄失敗: {e:?}");
                println!("ERR AUTH: 破棄に失敗しました");
            }
        },
        HostCommand::AuthStatus => match settings.device_credential() {
            Some((id, _)) => println!(
                "AUTH PAIRED {} {}",
                settings.device_tenant().unwrap_or_default(),
                id,
            ),
            None => println!("AUTH UNPAIRED"),
        },
        // JWT mint (HTTP) は一時スレッドで実行し、結果は EVT AUTH_* で届く
        HostCommand::AuthToken => {
            crate::auth_link::spawn_mint_test(settings.clone(), status.clone());
            println!("OK AUTH TOKEN");
        }
        // 端末登録の一回券 (ippoan/auth-worker#519、ippoan/alc-app-s3#204)。
        // USB からの要求時だけ HTTP を叩き、その場で応答行を返す (AuthToken の
        // 自己診断と違い EVT 経由の非同期にはしない — 運行者 PWA は応答行を
        // 待って端末登録するため)。**JWT / secret はホストへ出さない**
        HostCommand::AuthTicket => {
            if !kind.claim_ticket() {
                println!("ERR AUTH TICKET: unsupported");
            } else if settings.device_credential().is_none() {
                println!("ERR AUTH TICKET: not paired");
            } else {
                match crate::auth_link::fetch_claim_ticket(settings) {
                    Ok((ticket, expires_in)) => println!(
                        "{}",
                        alc_hub_core::pairing::auth_ticket_line(&ticket, expires_in)
                    ),
                    Err(e) => println!("ERR AUTH TICKET: {e}"),
                }
            }
        }
        HostCommand::AuthUrl { url } => match settings.set_auth_url(&url) {
            Ok(()) => println!("OK AUTH URL"),
            Err(e) => {
                log::error!("console: auth URL 保存失敗: {e:?}");
                println!("ERR AUTH: URL の保存に失敗しました");
            }
        },
        // 警告デバイス (VoiceS3R) 管理者認証用の ed25519 鍵対 (Refs #205)。
        // 秘密鍵 (seed) は NVS alarm_sk のみに留まり、USB には公開鍵と署名
        // しか出さない。**この口にそれ以外の応答を足さないこと**
        HostCommand::AuthKeygen { force } => {
            if !force && settings.alarm_sk().is_some() {
                println!("ERR AUTH: key exists");
            } else {
                let mut seed = [0u8; 32];
                unsafe { sys::esp_fill_random(seed.as_mut_ptr().cast(), seed.len()) };
                match settings.set_alarm_sk(&seed) {
                    Ok(()) => println!("{}", alc_hub_core::alarm_key::auth_pubkey_line(&seed)),
                    Err(e) => {
                        log::error!("console: alarm_sk 保存失敗: {e:?}");
                        println!("ERR AUTH: 鍵の保存に失敗しました");
                    }
                }
            }
        }
        HostCommand::AuthPubkey => match settings.alarm_sk() {
            Some(seed) => println!("{}", alc_hub_core::alarm_key::auth_pubkey_line(&seed)),
            None => println!("ERR AUTH: no key"),
        },
        // ★ **署名対象は nonce そのもの。ここに何かを足さないこと** — 管理者ログイン
        // (`/auth/device-login`) がこの署名を使っており、足すと 401 になる。
        // ボンド状態を返すのは下の `AUTH SIGNBP` (応答 prefix ごと別の口、Refs #249)
        HostCommand::AuthSign { nonce } => match settings.alarm_sk() {
            Some(seed) => match alc_hub_core::alarm_key::auth_sig_line(&seed, &nonce) {
                Ok(line) => println!("{line}"),
                Err(_) => println!("ERR AUTH: bad nonce"),
            },
            None => println!("ERR AUTH: no key"),
        },
        // キオスク端末の認証 (`/device/alarm-token`) 用。署名対象は
        // `<nonce>|bp=<1|0>` で、ブラウザは素通しするだけなので、血圧計の有無が
        // **鍵で裏付けられた端末の申告**になる。値は hub-ble が観測したボンド状態
        // (HubStatus::bp_bonded) を使う — `OMRON BP ON|OFF` (意思設定) とは
        // 別物なので取り違えないこと。
        //
        // ★ **観測前 (`bp_read` が false) は署名しない** (#269)。既定値の
        // `false` を `bp=0` として署名すると、血圧計が繋がっている端末が
        // 「無い」と鍵付きで申告してしまう。判定は hub-core の述語 1 本
        // (`device::bp_report` → `alarm_key::auth_sigbp_response`)
        HostCommand::AuthSignBp { nonce } => match settings.alarm_sk() {
            Some(seed) => println!(
                "{}",
                alc_hub_core::alarm_key::auth_sigbp_response(&seed, &nonce, wait_bp_report(status))
            ),
            None => println!("ERR AUTH: no key"),
        },
        // cf-alc-recorder 常時接続 (ws_uplink.rs)
        HostCommand::WsUrl { url } => match settings.set_ws_url(&url) {
            Ok(()) => println!("OK WS URL"),
            Err(e) => {
                log::error!("console: WS URL 保存失敗: {e:?}");
                println!("ERR WS: URL の保存に失敗しました");
            }
        },
        HostCommand::WsStatus => {
            let st = status.lock().map(|s| s.clone()).unwrap_or_default();
            println!(
                "WS CONNECTED={} QUEUE={} SEQ={}",
                u8::from(st.ws_connected),
                st.ws_queue_len,
                st.ws_last_seq,
            );
        }
        // 指静脈 (ippoan/vein-match#20)。読み取りと案内音声は `vein` feature の
        // 機 (Vein Station) だけが自前の console で捌く。それ以外の全機種は
        // ここで同じ文言を返す — ホストはこの行で「この端末では使えない」と分かる
        #[cfg(not(feature = "vein"))]
        HostCommand::VeinCapture
        | HostCommand::VeinSay(_)
        | HostCommand::VeinFingerQuery
        | HostCommand::VeinCancel
        | HostCommand::VeinTest(_)
        | HostCommand::Vein(_) => {
            println!("{}", alc_hub_core::vein::UNSUPPORTED_LINE)
        }
        other => return Some(other),
    }
    None
}

/// Omron 血圧計 (HEM-6231T) を拾うかの設定 (`OMRON BP ON|OFF` / `OMRON STATUS`)。
///
/// **[`handle_common`] には入れない** — BLE を積まない機 (印刷ブリッジ・警告
/// デバイス) が `OK OMRON BP=1` と答えると「設定したのに拾わない」になる。
/// 呼ぶのは `alc-hub-ble` を依存に持つ機だけ (CoreS3 の [`crate::host_link`] と
/// タイムカード端末 = Atom VoiceS3R)。**機種ごとに書き写さないこと** —
/// NVS のキーと応答文言が割れると `/device/setup` からの設定が機種で分かれる。
///
/// 戻り値は [`handle_common`] と同じ規約 (処理しなかったコマンドを `Some` で返す)。
///
/// `status.omron_bp` も併せて更新する — hub-ble はスキャンのたびにこちらを読む
/// ので、CoreS3 では**再起動なしで**切り替わる。タイムカード端末は BLE タスク
/// 自体を起動時の設定で立てるかどうか決めるため、**OFF → ON は再起動が要る**
/// (`crates/atoms3-timecard/src/main.rs` の `EVT BLE_DISABLED` 参照)。
#[must_use]
pub fn handle_omron(
    command: HostCommand,
    status: &SharedStatus,
    settings: &Settings,
) -> Option<HostCommand> {
    match command {
        HostCommand::OmronBp { enabled } => match settings.set_omron_bp(enabled) {
            Ok(()) => {
                if let Ok(mut st) = status.lock() {
                    st.omron_bp = enabled;
                }
                println!("OK OMRON BP={}", u8::from(enabled));
            }
            Err(e) => {
                log::error!("console: OMRON BP 保存失敗: {e:?}");
                println!("ERR OMRON: 保存に失敗しました");
            }
        },
        HostCommand::OmronStatus => println!("OMRON BP={}", u8::from(settings.omron_bp())),
        other => return Some(other),
    }
    None
}

/// シリアル OTA (`OTA SERIAL <size> <flavor>` / `OTA CONFIRM`、Refs #279)。
///
/// **[`handle_common`] には入れない** — 受信は reader の生バイトモード
/// ([`feed_serial_ota`]。[`spawn_reader`] と CoreS3 の [`crate::host_link`] が持つ) が
/// 前提で、確定待ちの見張り ([`crate::ota::spawn_serial_confirm_watch`]) を起動で
/// 呼ぶ機だけが受けてよい。見張りの無い機が受けると、`OTA CONFIRM` が来なかった
/// ときに戻らない。今呼ぶのはタイムカード端末 (`station` が本命)・CoreS3
/// (Refs ippoan/alc-app#403)・警告デバイス (atoms3-alarm、Refs ippoan/alc-app#425) だけ。
///
/// `flavor` は [`handle_common`] に渡すものと同じ語。ホストの `<flavor>` と
/// 違えば `OTA ERR flavor` で断る。
/// 戻り値は [`handle_common`] と同じ規約 (処理しなかったコマンドを `Some` で返す)
#[must_use]
pub fn handle_ota_serial(
    command: HostCommand,
    status: &SharedStatus,
    settings: &Settings,
    flavor: &'static str,
) -> Option<HostCommand> {
    match command {
        HostCommand::OtaSerial { size, flavor: want } => {
            crate::ota::serial_begin(size, &want, flavor, status, settings)
        }
        HostCommand::OtaConfirm => crate::ota::confirm_serial(settings),
        other => return Some(other),
    }
    None
}

/// ホストが `PAIR <Unix 秒>` で渡した時刻で、まだ合っていない時計を合わせる。血圧計の日時の
/// 設定 (hub-ble) が使う。SNTP などで合っている時計には触らない
pub(crate) fn set_clock_if_unsynced(epoch_s: Option<u64>) {
    let min = alc_hub_core::uplink::MIN_SYNCED_MS;
    let Some(secs) = epoch_s.filter(|s| s.saturating_mul(1_000) >= min) else {
        return;
    };
    if alc_hub_common::status::epoch_ms() >= min {
        return;
    }
    let tv = sys::timeval {
        tv_sec: secs as _,
        tv_usec: 0,
    };
    // SAFETY: tv は呼び出しの間だけ読まれる。タイムゾーンは渡さない
    if unsafe { sys::settimeofday(&tv, core::ptr::null()) } != 0 {
        log::warn!("console: 時計を合わせられなかった");
    }
}

/// `PAIR` — 血圧計の再ペアリング要求 (Pages の「血圧計を再ペアリング」)。
///
/// ここではフラグを立てるだけで、ペアリング受付の開始は BLE ループ
/// (hub-ble) が行う (`PAIR CLEAR` のときだけ `EVT PAIR_CLEARED` / `EVT PAIR_ARMED <秒>` →
/// `EVT PAIR_OK` | `EVT PAIR_ERR` | `EVT PAIR_TIMEOUT`)。
/// **受付を開けている間だけ**機器のペアリング待ちの広告に接続する
pub fn handle_pair(command: HostCommand, pair_flag: &PairFlag) -> Option<HostCommand> {
    match command {
        HostCommand::BlePair { clear, epoch_s } => {
            set_clock_if_unsynced(epoch_s);
            alc_hub_common::control::request_pair(pair_flag, clear);
            println!("OK PAIR");
        }
        other => return Some(other),
    }
    None
}

/// 機種固有の分岐を**持たない**機のコンソール入口 (Refs ippoan/alc-app#353)。
///
/// [`spawn_reader`] → [`handle_common`] → [`handle_omron`] → [`handle_pair`] を
/// その順に連結し、どれも捌かなかった行には `ERR UNSUPPORTED (<kind の label>)`
/// を返す。名乗り (`DEVICE`) は [`handle_common`] が `kind` から直接返す。
///
/// **4 本目の `console.rs` を作らないため**に在る。`STATUS` / `OTA` はホストリンク
/// (LAN・版数・更新) を前提とするので [`handle_common`] には入れていないが、
/// それらを持たない機 (血圧計用 PC の測定台 = `atoms3-nfc` の VoiceS3R build) は
/// 機種固有の分岐が**ゼロ**になり、包むだけの写しができてしまう。
///
/// 機種固有の分岐を持つ機 (CoreS3 の [`crate::host_link`] / 印刷ブリッジ /
/// タイムカード端末 / 警告デバイス) は従来どおり自前の `console.rs` で同じ順に
/// 呼んでから固有分を捌く。**将来それらもこの入口 + 「固有分のクロージャ」へ
/// 寄せられる**が、本番稼働中のため今回は分けてある。
pub fn start_common(
    kind: HostKind,
    flavor: &'static str,
    status: SharedStatus,
    settings: Settings,
    pair_flag: PairFlag,
) -> Result<()> {
    spawn_reader(c"console", 8 * 1024, move |line| {
        let command = match parse_line(line, 0) {
            Ok(Some(command)) => command,
            Ok(None) => return, // 空行
            Err(err_response) => {
                println!("{err_response}");
                return;
            }
        };
        let Some(command) = handle_common(command, &status, &settings, kind, flavor) else {
            return;
        };
        let Some(command) = handle_omron(command, &status, &settings) else {
            return;
        };
        let Some(command) = handle_pair(command, &pair_flag) else {
            return;
        };
        log::debug!("console: unsupported command: {command:?}");
        println!("ERR UNSUPPORTED ({})", kind.label());
    })
}

/// 設定の読み書き (`CFG GET` / `CFG SET`) と Wi-Fi の接続テスト (`WIFI TEST`)・
/// 周りの一覧 (`WIFI SCAN`)。
/// Wi-Fi を持つ機の共通実装。`wifi` が `None` のビルド (CoreS3 の `lan`、#217) は
/// 接続テストだけを断る。`on_rotation` は画面の向きが入っていたときに呼ぶ
/// (画面の無い機は何もしない)
#[must_use]
pub fn handle_wifi_cfg(
    command: HostCommand,
    status: &SharedStatus,
    settings: &Settings,
    wifi: Option<&Wifi>,
    on_rotation: impl FnOnce(u16),
) -> Option<HostCommand> {
    match command {
        // 設定エクスポート: 1 行 JSON を CFG プレフィックスで返す
        HostCommand::CfgGet => println!("CFG {}", settings.export().to_json()),
        // 設定インポート: パスワードは伏せて応答
        HostCommand::CfgSet { json } => match DeviceConfig::from_json(&json) {
            Ok(cfg) => match settings.apply(&cfg) {
                Ok(()) => {
                    if let Some(deg) = cfg.rotation {
                        on_rotation(deg);
                    }
                    println!("OK CFG");
                }
                Err(e) => {
                    log::error!("console: CFG 適用失敗: {e:?}");
                    println!("ERR CFG: 保存に失敗しました");
                }
            },
            Err(msg) => println!("ERR CFG: {msg}"),
        },
        // 保存済み Wi-Fi 設定での接続テスト。失敗時は原因を切り分けて返す
        HostCommand::WifiTest => {
            // Wi-Fi を起こさないビルド (`lan`、#217)
            let Some(wifi) = wifi else {
                alc_hub_common::evtlog::emit("EVT WIFI_TEST NG lan");
                return None;
            };
            match settings.wifi_credentials() {
                Some((ssid, pass)) => match wifi.connect_with_diagnosis(&ssid, &pass) {
                    Ok(ip) => alc_hub_common::evtlog::emit(&format!("EVT WIFI_TEST OK {ip}")),
                    Err(reason) => {
                        wifi.mark_disconnected();
                        if let Ok(mut st) = status.lock() {
                            st.push_event(now_ms(), "WiFi テスト失敗");
                        }
                        // SSID を含むので println のまま (evtlog の例外、#215)
                        println!("EVT WIFI_TEST NG {reason}");
                    }
                },
                None => alc_hub_common::evtlog::emit(
                    "EVT WIFI_TEST NG 保存済み Wi-Fi 設定がありません",
                ),
            }
        }
        // 周りの Wi-Fi の一覧。SSID を含むので println のまま (evtlog の例外、#215)
        HostCommand::WifiScan => match wifi.map(Wifi::scan) {
            Some(Ok(aps)) => println!("{}", alc_hub_core::wifi_scan::line(&aps)),
            Some(Err(e)) => println!("ERR WIFI SCAN: {e:#}"),
            None => println!("ERR WIFI SCAN: lan"),
        },
        other => return Some(other),
    }
    None
}

/// LAN (W5500) 専用機の `OTA <url>`。**リンクアップ前に lwip を叩くと assert
/// リブートする**ため、`ETH_CONNECTED` を待たせる (printer::spawn_print と同じ理由)。
pub fn handle_ota_lan_guarded(url: String, status: &SharedStatus) {
    let lan_up = status.lock().map(|s| s.lan_link).unwrap_or(false);
    if lan_up {
        crate::ota::spawn_update(url, status.clone(), None);
        println!("OK OTA");
    } else {
        println!("ERR OTA: LAN 未接続 (ETH_CONNECTED を待ってください)");
    }
}
