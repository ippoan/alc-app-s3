//! クレート間で共有する制御フラグ。
//!
//! I/O クレート (hub-ble / hub-wifi / hub-drivers) が互いに直接依存せずに
//! 連携するための、小さな共有プリミティブを置く。

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

/// 血圧計のペアリングの受付を開く要求。値は [`PAIR_NONE`] / [`PAIR_ADD`] / [`PAIR_CLEAR`]。
/// host_link (hub-drivers) がセットし、BLE ループ (hub-ble) が消費する。
pub type PairFlag = Arc<AtomicU8>;

/// 要求なし
pub const PAIR_NONE: u8 = 0;
/// 今の登録を残したまま受け付ける
pub const PAIR_ADD: u8 = 1;
/// 全ボンドを消してから受け付ける
pub const PAIR_CLEAR: u8 = 2;

pub fn new_pair_flag() -> PairFlag {
    Arc::new(AtomicU8::new(PAIR_NONE))
}

/// 受付を開くよう頼む
pub fn request_pair(flag: &PairFlag, clear: bool) {
    flag.store(if clear { PAIR_CLEAR } else { PAIR_ADD }, Ordering::SeqCst);
}

/// 「次のスキャン前に登録した血圧計のボンドを外す」要求フラグ (Refs ippoan/alc-app#401)。
/// ws_uplink (hub-drivers) の下り command `bp_unbond` がセットし、BLE ループ (hub-ble) が
/// 消費する。片方向 — 結果は `EVT BP_UNBOND` と `bp_status` で見る
pub type BpUnbondFlag = Arc<AtomicBool>;

pub fn new_bp_unbond_flag() -> BpUnbondFlag {
    Arc::new(AtomicBool::new(false))
}
