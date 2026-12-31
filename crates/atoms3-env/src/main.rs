//! alc-hub-atoms3-env: 環境センサー端末 (Atom VoiceS3R + ENV III)。
//!
//! 温度・湿度・気圧を 1 分ごとに測り、Wi-Fi で専用の Worker へ送る。更新 (OTA) も
//! 同じ経路で受ける。**この crate はピンの割り当てと起動順だけ** — 中身は共通部品:
//!
//! - 測定・送信・更新の確定と戻し: [`alc_hub_drivers::env`]
//! - Wi-Fi の接続維持と Improv での設定: `alc_hub_wifi`
//! - ホストコンソール: [`alc_hub_drivers::console`] (本機固有は [`console`] の 2 つだけ)
//!
//! # ピン
//!
//! Grove (ENV III): SDA=G2 / SCL=G1。本体の音・ボタンは使わない。
//!
//! # 起動順
//!
//! `crashlog::init` は `heap::start` より前 (crates/atoms3-alarm/src/main.rs と同じ理由)。

mod console;

use std::sync::{Arc, Mutex};

use alc_hub_common::{
    config,
    settings::Settings,
    status::{HubStatus, SharedStatus},
};
use alc_hub_drivers::{crashlog, env, heap, ota};
use alc_hub_wifi::{improv::Improv, wifi::Wifi};
use anyhow::Result;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::{
    delay::FreeRtos,
    i2c::{config::Config as I2cConfig, I2cDriver},
    peripherals::Peripherals,
    units::Hertz,
};
use esp_idf_svc::nvs::EspDefaultNvsPartition;

fn main() -> Result<()> {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();
    config::set_firmware_version(env!("CARGO_PKG_VERSION"));
    crashlog::init();
    log::info!("alc-hub-atoms3-env v{} 起動", config::firmware_version_full());

    let p = Peripherals::take()?;
    let nvs = EspDefaultNvsPartition::take()?;
    let settings = Settings::new(nvs.clone())?;
    ota::report_previous_rollback(&settings);
    let status: SharedStatus = Arc::new(Mutex::new(HubStatus::default()));
    heap::start(Arc::clone(&status))?;

    let wifi = Wifi::new(p.modem, EspSystemEventLoop::take()?, nvs, Arc::clone(&status))?;
    let improv = Improv::new(
        settings.clone(),
        wifi.clone(),
        Arc::clone(&status),
        "alc-hub-atoms3-env",
        "M5Stack Atom VoiceS3R",
    );

    let i2c = I2cDriver::new(
        p.i2c0,
        p.pins.gpio2,
        p.pins.gpio1,
        &I2cConfig::new().baudrate(Hertz(100_000)),
    )?;
    // 起動ごとの番号は乱数。NVS の起動カウンタは書き込みに失敗すると 0 を返し、
    // 起動をまたいで (boot, seq) が重なって測定が重複扱いで捨てられる
    let boot = unsafe { esp_idf_svc::sys::esp_random() };
    let env = env::start(i2c, wifi.clone(), Arc::clone(&status), settings.clone(), boot)?;

    // シリアル OTA の確定待ちの見張り。コンソールより前に立てる (atoms3-alarm と同じ)
    ota::spawn_serial_confirm_watch(settings.clone());
    console::start(env, status, settings.clone(), wifi.clone(), improv)?;
    wifi.spawn_keepalive(settings)?;

    // 仕事は全部スレッドが持つ。main は抜けない (抜けると Peripherals が落ちる)
    loop {
        FreeRtos::delay_ms(60_000);
    }
}
