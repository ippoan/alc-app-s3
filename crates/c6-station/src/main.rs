//! alc-hub-c6-station: Vein Station の ESP32-C6 版。
//!
//! 基板は vein-base の `pcb/station_board/build_board_d.py` (print_d)。Atom VoiceS3R の
//! 代わりに ESP32-C6-WROOM-1-N8 を直に載せ、USB 1 本で PC につなぐ。LAN も Wi-Fi も使わず、
//! 測定値と打刻は USB の行 (JSON / `EVT …`) だけで host へ出す。
//!
//! # 配線 (正本は build_board_d.py。変えるときは両方直す)
//!
//! - FC-1200 (RS232、SP3232 経由): UART1 TX=G10 / RX=G11
//! - Unit NFC (Grove J6): SDA=G4 / SCL=G5 (プルアップは基板側)
//! - PC: 内蔵の USB Serial/JTAG (G12 / G13、基板上の USB ハブのポート 1)
//!
//! # atoms3-timecard の `station` との違い
//!
//! 指静脈・音・本体ボタン・PSRAM が無い。**中身は同じ共有 crate** (`alc_hub_ble` /
//! `alc_hub_drivers` の `rs232`・`nfc`・`recorder`・`console`) で、ここは配線だけ。
//! 名乗りも同じ `DEVICE timecard` で、ビルド種別 (`FLAVOR=timecard-c6`) だけ違う —
//! `OTA SERIAL` はこの語を照合するので、S3 用のイメージを流し込まれても断る。
//!
//! BLE は常に起こす (血圧計を受けるための基板)。血圧計を拾うかは `OMRON BP ON|OFF`
//! (NVS、既定 OFF) で、体温計は常に拾う。

mod console;

use std::sync::{mpsc, Arc, Mutex};

use alc_hub_common::{
    config, control, evtlog,
    settings::Settings,
    status::{HubStatus, SharedStatus},
};
use alc_hub_drivers::{
    crashlog, heap,
    nfc::{self, NfcEvent},
    ota, recorder, rs232,
    timecard::Punch,
};
use anyhow::Result;
use esp_idf_svc::{
    hal::{delay::FreeRtos, peripherals::Peripherals},
    nvs::EspDefaultNvsPartition,
};

/// nfc_shim (C++ 側) に立てさせる I2C ポート。本機は他に I2C を使わない
const I2C_PORT_NFC: i32 = 0;

fn main() -> Result<()> {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();
    config::set_firmware_version(env!("CARGO_PKG_VERSION"));
    // heap::start より前に必ず呼ぶ (heap.rs の note() がこのリングに書く)
    let (_reset_code, crash) = crashlog::init();
    log::info!(
        "alc-hub-c6-station v{} 起動",
        config::firmware_version_full()
    );

    let p = Peripherals::take()?;
    let settings = Settings::new(EspDefaultNvsPartition::take()?)?;
    ota::report_previous_rollback(&settings);

    let omron_bp = settings.omron_bp();
    let status: SharedStatus = Arc::new(Mutex::new(HubStatus {
        omron_bp,
        ..HubStatus::default()
    }));
    heap::start(Arc::clone(&status))?;

    // `PAIR` は console が立てて BLE が消費する (両方に同じものを渡す)
    let pair_flag = control::new_pair_flag();
    console::start(
        Arc::clone(&status),
        settings.clone(),
        Arc::clone(&pair_flag),
    )?;
    ota::spawn_serial_confirm_watch(settings.clone());

    // 上り (WS) と画面は無いが、共有の recorder / rs232 / hub-ble が送り先を要る。
    // 受け側は下のループで読み捨てる (drop すると送信側のスレッドがエラーを見る)
    let (ws_tx, ws_rx) = mpsc::channel();
    let (ui_tx, ui_rx) = mpsc::channel();
    if let Some(snap) = &crash {
        crashlog::report(snap, &ws_tx, &status);
    }

    // 測定値 (FC-1200 / 血圧 / 体温) を JSON 行で USB へ出す
    let (meas_tx, meas_rx) = mpsc::channel();
    recorder::start(
        meas_rx,
        ui_tx.clone(),
        Arc::clone(&status),
        settings.clone(),
        ws_tx.clone(),
        None,
    )?;

    rs232::start(
        p.uart1,
        p.pins.gpio10,
        p.pins.gpio11,
        Arc::clone(&status),
        meas_tx.clone(),
        ui_tx.clone(),
    )?;
    evtlog::emit("EVT STATION RS232 TX=G10 RX=G11 LAN=0 CHIP=C6");

    alc_hub_ble::start(
        Arc::clone(&status),
        meas_tx,
        ui_tx,
        Arc::new(alc_hub_core::coex::RadioCoex::new()),
        pair_flag,
        // 1 台分のボンドを外す要求は WS からしか来ない
        control::new_bp_unbond_flag(),
        settings,
    )?;
    evtlog::emit(&format!("EVT BLE_ENABLED omron_bp={}", u8::from(omron_bp)));

    nfc::start(
        I2C_PORT_NFC,
        p.pins.gpio4.into(),
        p.pins.gpio5.into(),
        // どちらも atoms3-timecard と同じ値 (理由は nfc::PollOrder / PresenceGate の doc)
        nfc::PollOrder::LicenseFirst,
        nfc::PresenceGate::AlwaysPoll,
        status,
        on_card,
    )?;
    nfc::start_stall_watch()?;

    loop {
        FreeRtos::delay_ms(100);
        while ui_rx.try_recv().is_ok() {}
        while ws_rx.try_recv().is_ok() {}
    }
}

/// カードを 1 枚読めたとき: 打刻の `EVT` 行を USB へ出す (行の形は CoreS3 と共有)
fn on_card(event: &NfcEvent) {
    match Punch::from_event(event) {
        Some(punch) => println!(
            "{}",
            alc_hub_core::timecard::evt_line(&punch.card_id, punch.kind)
        ),
        None => {
            if let NfcEvent::MultipleCards = event {
                evtlog::emit("EVT NFC_MULTI_CARD");
            }
        }
    }
}
