//! ESP32-C6 版 Vein Station のホストコンソール (USB Serial/JTAG、行指向)。
//!
//! コマンドの中身はすべて共通実装 (`alc_hub_drivers::console`、正本は
//! docs/console-protocol.md)。本機固有なのは `STATUS` と、
//! 携帯 (HCE) への問いに使う値を受ける `HCE VALUE` だけ。

use alc_hub_common::{
    config,
    control::PairFlag,
    settings::Settings,
    status::{epoch_ms, SharedStatus},
};
use alc_hub_core::{
    protocol::{parse_line, HostCommand, HostKind},
    uplink::MIN_SYNCED_MS,
};
use alc_hub_drivers::{console, nfc::phone};
use anyhow::Result;

/// ビルド種別の語 (`DEVICE … FLAVOR=<語>`、`OTA SERIAL` の照合)
const FLAVOR: &str = "timecard-c6";

pub fn start(status: SharedStatus, settings: Settings, pair_flag: PairFlag) -> Result<()> {
    // 受信リングはシリアル OTA のチャンクを丸ごと受ける広い方。スタック 16 KB は
    // `AUTH SIGN` (ed25519) が 8 KB であふれたため (atoms3-timecard の console.rs)
    let rx = console::USB_RX_BUFFER_SERIAL_OTA_BYTES;
    console::spawn_reader_rx(c"console", 16 * 1024, rx, move |line| {
        handle_line(line, &status, &settings, &pair_flag)
    })
}

fn handle_line(line: &str, status: &SharedStatus, settings: &Settings, pair_flag: &PairFlag) {
    let command = match parse_line(line, 0) {
        Ok(Some(command)) => command,
        Ok(None) => return, // 空行
        Err(err_response) => {
            println!("{err_response}");
            return;
        }
    };
    let rest = console::handle_common(command, status, settings, HostKind::Timecard, FLAVOR)
        .and_then(|c| console::handle_ota_serial(c, status, settings, FLAVOR))
        .and_then(|c| console::handle_omron(c, status, settings))
        .and_then(|c| console::handle_pair(c, pair_flag));
    match rest {
        None => {}
        Some(HostCommand::Status) => {
            let epoch = epoch_ms();
            println!(
                "STATUS LAN=0 IP=- VER={} CLOCK={} EPOCH={epoch}",
                config::firmware_version_full(),
                u8::from(epoch >= MIN_SYNCED_MS),
            );
        }
        // 携帯 (HCE) への問いに使う値。NFC のスレッドが期限まで使う (中身は応答に載せない)
        Some(HostCommand::HceValue { value, secs }) => {
            phone::set_value(value, secs);
            println!("OK HCE VALUE");
        }
        Some(other) => {
            log::debug!("console: unsupported command: {other:?}");
            println!("ERR UNSUPPORTED ({})", HostKind::Timecard.label());
        }
    }
}
