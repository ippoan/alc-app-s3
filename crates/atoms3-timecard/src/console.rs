//! タイムカード端末のホストコンソール (USB Serial/JTAG、行指向)。
//!
//! 読み出しスレッドと機種非依存のコマンド (PING / DEVICE / HEAP / LOG / AUTH /
//! WS) は `alc_hub_drivers::console` が持つ (正本は
//! [`docs/console-protocol.md`](../../../docs/console-protocol.md))。
//! ここに書くのは**本機固有の分岐だけ** (`STATUS` と `OTA`、`vein` feature の `VEIN`)。
//! **印刷ブリッジや CoreS3 から丸写ししないこと** —
//! とくに `AUTH SET` (device credential を NVS へ書く口) を機種ごとに増やすと
//! provisioning の挙動が割れる。
//!
//! # 対応コマンド (ホスト → 端末)
//!
//! | コマンド | 説明 |
//! |---|---|
//! | `PING` | 疎通確認 (`PONG` 応答、共通実装) |
//! | `STATUS` | `STATUS LAN=1 IP=192.168.11.72 VER=0.1.0+abc1234 CLOCK=1 EPOCH=1788533000000` 応答 |
//! | `HEAP` / `HEAP DUMP` / `LOG DUMP` | ヒープ概況 / 詳細 / 直近ログ (共通実装) |
//! | `OTA <url>` | オンラインアップデート (`EVT OTA_*`、LAN 確立を待つ) |
//! | `OTA SERIAL <size> <flavor>` / `OTA CONFIRM` | シリアル OTA (共通実装 `console::handle_ota_serial`、Refs #279)。LAN の無い `station` 向け。確定待ちの見張りは main.rs |
//! | `AUTH SET/UNPAIR/STATUS/TOKEN/URL` | device credential 管理 (共通実装) |
//! | `WS URL <url>` / `WS STATUS` | cf-alc-recorder 常時接続の URL 上書き / 状態 (共通実装) |
//! | `PAIR` | 血圧計のペアリング (120 秒の受付、登録は機種ごとに 1 台、共通実装)。Pages の「血圧計を再ペアリング」から届く |
//! | `OMRON BP ON\|OFF` / `OMRON STATUS` | 血圧計 (HEM-6231T) を拾うか (共通実装、既定 OFF)。**ON にしたら再起動が要る** — main.rs 冒頭の「血圧計」節 |
//! | `THERMO ON\|OFF` / `THERMO STATUS` | 体温計につなぐか (共通実装、保存しない・電源投入時は ON)。`OK THERMO=<0\|1>` / `THERMO=<0\|1>`。運行管理者の画面の間はホストが OFF にする |
//! | `VEIN CAPTURE` | 指静脈を読む (`vein` feature)。`VEIN CHARA <hex>` / `ERR VEIN <reason>`。feature 無しは共通実装が `ERR VEIN: unsupported` |
//! | `VEIN SAY PLACE\|AGAIN\|ENROLLED\|FAILED` | 案内音声 (`vein` feature)。`OK VEIN SAY <x>` |
//! | `VEIN CANCEL` | 走っている照合 (`VEIN IDENTIFY` 系・`VEIN VERIFY`・`VEIN AUTO` の照合) を打ち切る (`vein` feature)。照合中は照合の応答が `ERR VEIN CANCELED` (自動は `EVT VEIN AUTO ERR CANCELED`)、照合が無ければ `VEIN CANCELED IDLE` |
//! | `VEIN FINGER?` | 指の有無を 1 回問い合わせる (`vein` feature)。`VEIN FINGER 0\|1` / `ERR VEIN UNSUPPORTED` / `ERR VEIN <reason>` |
//! | `VEIN ENROLL <id>` / `VEIN IDENTIFY [KEEP]` / `VEIN SYNC WRITE\|CLEAR …` | 照合をモジュールで行う本番の口 (`vein` feature、ippoan/alc-app#436)。行の形は docs/console-protocol.md |
//! | `HB OK` / `HB NG <reason>` (末尾 `call=0\|1` / `grace=<秒>`) | 警告デバイスの heartbeat (`vein` feature)。**返信しない**。初回で武装し、途切れたら鳴る (main.rs の「警告デバイスを兼ねる」節) |
//! | `HB OFF` | 監視停止 (`vein` feature)。`OK HB OFF` |
//! | `HCE VALUE <16 桁> <1〜300>` | 携帯 (HCE) への問いに使う値と残り秒 (`vein-gps` feature、ippoan/alc-app#1250)。`OK HCE VALUE` / `ERR HCE VALUE`。答えは `EVT PHONE …` |
//!
//! `DEVICE`・`STATUS` 以外のコマンドを起動後に初めて受けたとき、その応答の前に
//! `EVT BOOT_REPORT seq=<n> reset=<name> cause=<cause>` を 1 回だけ出す (docs/console-protocol.md §3)。
//!
//! `vein` feature の `STATUS` は行末に ` ALARM=<state>/<cause>/…` を足す (CoreS3 の host_link と同じ欄)。

use alc_hub_common::{
    config,
    control::PairFlag,
    settings::Settings,
    status::{epoch_ms, SharedStatus},
};
#[cfg(feature = "vein")]
use alc_hub_core::alarm::SharedMonitor;
use alc_hub_core::protocol::{parse_line, HostCommand, HostKind};
use alc_hub_core::self_reboot;
use alc_hub_core::uplink::MIN_SYNCED_MS;
#[cfg(feature = "vein")]
use alc_hub_drivers::alarm;
use alc_hub_drivers::console;
#[cfg(feature = "vein")]
use alc_hub_drivers::vein;
use anyhow::Result;

/// ビルド種別の語 (`DEVICE … FLAVOR=<語>`、`OTA SERIAL` の照合、Refs #279)。
/// `vein-gps` は `vein` を、`vein` は `station` を含むので、含む側を先に見る
pub const FLAVOR: &str = if cfg!(feature = "vein-gps") {
    "timecard-vein-gps"
} else if cfg!(feature = "vein") {
    "timecard-vein"
} else if cfg!(feature = "station") {
    "timecard-station"
} else {
    "timecard"
};

pub fn start(
    status: SharedStatus,
    settings: Settings,
    pair_flag: PairFlag,
    boot_report: String,
    #[cfg(feature = "vein")] vein: vein::Link,
    #[cfg(feature = "vein")] monitor: SharedMonitor,
) -> Result<()> {
    // 起動の報告 (`EVT BOOT_REPORT`)。起動ごとに 1 回、PC が機種の判定を終えてから出す
    let mut boot_report = Some(boot_report);
    // シリアル OTA を受けるので、USB の受信リングは広い方 (チャンクを丸ごと受ける。
    // Refs ippoan/alc-app#425)
    let rx = console::USB_RX_BUFFER_SERIAL_OTA_BYTES;
    // スタックは 16 KB。指静脈の命令 (`VEIN …`) を足すにつれて 1 行の処理が深くなり、8 KB では
    // `AUTH SIGN` (ed25519) で console のスタックがあふれて再起動していた (2026-11-01 実機。
    // 起動直後は通り、BLE が動き出した後の署名で `stack overflow in task console` → 再起動)
    console::spawn_reader_rx(c"console", 16 * 1024, rx, move |line| {
        if boot_report.is_some() && self_reboot::triggers_report(line) {
            if let Some(report) = boot_report.take() {
                alc_hub_common::evtlog::emit(&report);
            }
        }
        handle_line(
            line,
            &status,
            &settings,
            &pair_flag,
            #[cfg(feature = "vein")]
            &vein,
            #[cfg(feature = "vein")]
            &monitor,
        )
    })
}

fn handle_line(
    line: &str,
    status: &SharedStatus,
    settings: &Settings,
    pair_flag: &PairFlag,
    #[cfg(feature = "vein")] vein: &vein::Link,
    #[cfg(feature = "vein")] monitor: &SharedMonitor,
) {
    let command = match parse_line(line, 0) {
        Ok(Some(command)) => command,
        Ok(None) => return, // 空行
        Err(err_response) => {
            println!("{err_response}");
            return;
        }
    };

    // 機種に依らないコマンドは共通実装へ (hub-drivers/src/console.rs)。
    // 捌かれなかったものだけがここへ落ちてくる
    let Some(command) =
        console::handle_common(command, status, settings, HostKind::Timecard, FLAVOR)
    else {
        return;
    };
    // シリアル OTA (LAN の無い `station` の更新口、Refs #279)。確定待ちの見張りは
    // main.rs が起動で立てる (`ota::spawn_serial_confirm_watch`)
    let Some(command) = console::handle_ota_serial(command, status, settings, FLAVOR) else {
        return;
    };
    // 血圧計 (HEM-6231T) の設定も共通実装へ (CoreS3 の host_link と同じ口)。
    // **本機は BLE を起動時の設定で立てる**ので、OFF → ON の反映には再起動が
    // 要る (main.rs 冒頭の「血圧計」節)
    let Some(command) = console::handle_omron(command, status, settings) else {
        return;
    };
    // 血圧計の再ペアリング要求も共通実装へ (Pages の「血圧計を再ペアリング」)。
    // 本機の BLE が立っていない (`OMRON BP OFF`) ときはフラグが消費されないだけ
    let Some(command) = console::handle_pair(command, pair_flag) else {
        return;
    };

    match command {
        HostCommand::Status => {
            let (lan, ip) = status
                .lock()
                .map(|s| (s.lan_link, s.lan_ip.clone()))
                .unwrap_or_default();
            // CLOCK は SNTP が効いているかの唯一の観測点。**打刻端末では時刻が命**
            // で、未同期のまま送ると 1970 起点の打刻が静かに入る (範囲内なので
            // DB 側で NULL にもならない)。判定は送信側と同じ MIN_SYNCED_MS を
            // 使う — ここだけ別の閾値にすると「CLOCK=1 なのに補正が走る」がありうる
            let epoch = epoch_ms();
            #[allow(unused_mut)]
            let mut line = format!(
                "STATUS LAN={} IP={} VER={} CLOCK={} EPOCH={}",
                u8::from(lan),
                if ip.is_empty() { "-" } else { &ip },
                config::firmware_version_full(),
                u8::from(epoch >= MIN_SYNCED_MS),
                epoch,
            );
            // 警告デバイスの状態 (`vein`)。CoreS3 の host_link と同じ欄を行末に足す
            #[cfg(feature = "vein")]
            alarm::with_monitor(monitor, |m, now| {
                line.push(' ');
                line.push_str(&m.status_field(now));
            });
            println!("{line}");
        }
        // 警告デバイスの heartbeat (`vein`)。**応答を返さない** — 3 秒ごとに来る。
        // 状態遷移はここでは起こさず、鳴動ループ (alarm_loop.rs) の tick が判定する
        #[cfg(feature = "vein")]
        HostCommand::Heartbeat {
            ok,
            reason,
            call,
            grace,
        } => alarm::apply_heartbeat(monitor, ok, reason.as_deref(), call, grace),
        #[cfg(feature = "vein")]
        HostCommand::HeartbeatOff => {
            alarm::disarm(monitor);
            println!("OK HB OFF");
        }
        // オンラインアップデート (進捗・結果は EVT OTA_*)
        HostCommand::Ota { url } => console::handle_ota_lan_guarded(url, status),
        // 指静脈 (Vein Station)。読み取りの結果は vein スレッドが後から 1 行で出す
        #[cfg(feature = "vein")]
        HostCommand::VeinCapture => vein.capture(),
        #[cfg(feature = "vein")]
        HostCommand::VeinSay(voice) => vein.say(voice),
        #[cfg(feature = "vein")]
        HostCommand::VeinFingerQuery => vein.finger_query(),
        // 走っている照合を打ち切る。列に積まずに印を立てる (照合中なら応答は照合の側)
        #[cfg(feature = "vein")]
        HostCommand::VeinCancel => vein.cancel(),
        #[cfg(feature = "vein")]
        HostCommand::VeinTest(cmd) => vein.test(cmd),
        #[cfg(feature = "vein")]
        HostCommand::Vein(cmd) => vein.run(cmd),
        // 携帯 (HCE) への問いに使う値。NFC のスレッドが期限まで使う (中身は応答に載せない)
        #[cfg(feature = "vein-gps")]
        HostCommand::HceValue { value, secs } => {
            alc_hub_drivers::nfc::phone::set_value(value, secs);
            println!("OK HCE VALUE");
        }
        // 本体の LED (LP5562)。挿した複数台のどれかを見分ける試験用 (ippoan/alc-app#436)
        HostCommand::Led { r, g, b, w } => match alc_hub_drivers::es8311::set_led(r, g, b, w) {
            Ok(()) => println!("OK LED {r} {g} {b} {w}"),
            Err(e) => println!("ERR LED: {e}"),
        },
        // 本機で意味を持たないコマンド (画面遷移 / 印刷 / BLE / Wi-Fi / CFG 等)
        other => {
            log::debug!("console: unsupported command: {other:?}");
            println!("ERR UNSUPPORTED ({})", HostKind::Timecard.label());
        }
    }
}
