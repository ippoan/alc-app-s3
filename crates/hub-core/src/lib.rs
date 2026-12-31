//! alc-hub-cores3 の純粋ロジック。
//!
//! ESP-IDF (xtensa) に依存しないコードをここへ分離し、ホスト上で単体テスト・
//! カバレッジ計測を可能にする (ippoan/rust-alc-api の alc-core と同じ役割)。
//! 本クレートのファイルは `coverage_100.toml` に登録され、PR CI で
//! ラインカバレッジ 100% が強制される。

pub mod alarm;
pub mod alarm_key;
pub mod board;
pub mod boot_history;
pub mod bp_bonds;
pub mod cfg;
pub mod clock;
pub mod coex;
pub mod crashlog;
pub mod desfire;
pub mod device;
pub mod env;
pub mod fc1200;
pub mod gps;
pub mod gps_report;
pub mod gw;
pub mod ieee11073;
pub mod improv;
pub mod layout;
pub mod machine_token;
pub mod nfc_login;
pub mod nfc_stall;
pub mod nfc_sticky;
pub mod nfc_tap;
pub mod nfca_uid;
pub mod omron_mem;
pub mod ota_image;
pub mod pairing;
pub mod phone_hce;
pub mod printer;
pub mod protocol;
pub mod pwalog;
pub mod rtc;
pub mod self_reboot;
pub mod session;
pub mod tenko;
pub mod tenko_prompt;
pub mod timecard;
pub mod uplink;
pub mod usb5v;
pub mod vein;
pub mod vitals;
pub mod wdt_gate;
pub mod wifi_scan;
