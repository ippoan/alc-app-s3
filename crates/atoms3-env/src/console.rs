//! 環境センサー端末のホストコンソール。本機固有は `ENV …` と `STATUS`、`OTA <url>` だけで、
//! 残りは共通実装 (`alc_hub_drivers::console`、正本は docs/console-protocol.md)。

use alc_hub_common::{
    config,
    settings::Settings,
    status::SharedStatus,
};
use alc_hub_core::protocol::{parse_line, HostCommand, HostKind};
use alc_hub_drivers::{console, env::SharedSnapshot, ota};
use alc_hub_wifi::{improv::Improv, wifi::Wifi};
use anyhow::Result;

const KIND: HostKind = HostKind::Env;

pub fn start(
    snapshot: SharedSnapshot,
    status: SharedStatus,
    settings: Settings,
    wifi: Wifi,
    improv: Improv,
) -> Result<()> {
    console::spawn_reader_improv(c"console", 12 * 1024, Some(improv), move |line| {
        match parse_line(line, 0) {
            Ok(Some(command)) => handle(command, &snapshot, &status, &settings, &wifi),
            Ok(None) => {} // 空行
            Err(response) => println!("{response}"),
        }
    })
}

fn handle(
    command: HostCommand,
    snapshot: &SharedSnapshot,
    status: &SharedStatus,
    settings: &Settings,
    wifi: &Wifi,
) {
    let rest = console::handle_common(command, status, settings, KIND, KIND.label())
        .and_then(|c| console::handle_ota_serial(c, status, settings, KIND.label()))
        .and_then(|c| console::handle_wifi_cfg(c, status, settings, Some(wifi), |_| {}));
    match rest {
        None => {}
        Some(HostCommand::Env(command)) => match settings.set_env(&command) {
            Ok(()) => println!("OK ENV"),
            Err(e) => {
                log::error!("console: ENV の保存失敗: {e:?}");
                println!("ERR ENV: 保存に失敗しました");
            }
        },
        Some(HostCommand::Status) => {
            let s = snapshot.lock().map(|s| s.clone()).unwrap_or_default();
            let ip = status.lock().map(|s| s.wifi_ip.clone()).unwrap_or_default();
            println!(
                "STATUS WIFI={} IP={} {} QUEUED={} SENT={} TOKEN={} VER={}",
                u8::from(!ip.is_empty()),
                if ip.is_empty() { "-" } else { &ip },
                s.reading.label(),
                s.queued,
                s.sent,
                u8::from(settings.env_token().is_some()),
                config::firmware_version_full()
            );
        }
        Some(HostCommand::Ota { url }) => {
            ota::spawn_update(url, status.clone(), None);
            println!("OK OTA");
        }
        Some(_) => println!("ERR UNSUPPORTED ({})", KIND.label()),
    }
}
