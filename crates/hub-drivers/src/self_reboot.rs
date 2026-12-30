//! 自分の判断での再起動と、その理由の引き継ぎ (Refs ippoan/alc-app#1324)。
//!
//! **判定はここに書かない** — いつ再起動するか・何回までかは `alc_hub_core::self_reboot`
//! (ホストでテスト済み)。ここは `.noinit` の記録の読み書きと `esp_restart` だけを持つ。
//! 記録は 1 つ ([`Note`]) で、NVS には書かない (電源の入れ直しで自然に消える)。

use core::mem::MaybeUninit;
use std::sync::{Mutex, OnceLock};

use alc_hub_core::self_reboot::{Cause, Note};
use esp_idf_svc::{hal::delay::FreeRtos, sys};

/// 前の起動から引き継ぐ記録。`ArmedFlag` ([`crate::alarm`]) と同じく内部 RAM の `.noinit`
#[link_section = ".noinit"]
static mut NOTE: MaybeUninit<Note> = MaybeUninit::uninit();

/// 前の起動が残した再起動の理由。最初に触れたときに [`NOTE`] から 1 回だけ取り出す
static BOOT_CAUSE: OnceLock<&'static str> = OnceLock::new();

/// 書き手は鳴動ループと NFC の見張りの 2 スレッド
static LOCK: Mutex<()> = Mutex::new(());

fn note_ptr() -> *mut Note {
    // MaybeUninit<Note> は Note と同一レイアウト。u8/u32 は全ビットパターンが有効なので
    // 電源断後のゴミも読める — 信頼性は Note::on_boot の magic で判定する
    core::ptr::addr_of_mut!(NOTE) as *mut Note
}

/// 前の起動が自分の判断で再起動したときの理由 (`usb_silence` / `nfc_stall`、それ以外は `-`)。
/// 何度呼んでも同じ値
pub fn boot_cause() -> &'static str {
    BOOT_CAUSE.get_or_init(|| unsafe {
        let reset_code = sys::esp_reset_reason() as i32;
        let (cause, note) = note_ptr().read_volatile().on_boot(reset_code);
        note_ptr().write_volatile(note);
        cause
    })
}

/// 記録を書き換え、書き換えた後の値を返す
fn update(f: impl FnOnce(Note) -> Note) -> Note {
    // 起動時の整理 (ゴミの初期化) より先に触らない
    boot_cause();
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let note = f(note_ptr().read_volatile());
        note_ptr().write_volatile(note);
        note
    }
}

/// カードの読み取りが止まって再起動した、続けての回数
pub fn nfc_stalls() -> u8 {
    update(|n| n).nfc_stalls()
}

/// カードの読み取りが続けて動いたので、回数を 0 に戻す
pub fn clear_nfc_stalls() {
    update(Note::nfc_healthy);
}

/// 理由を残して再起動する。直前に出した行がシリアルへ出切るのを待つ
pub fn reboot(cause: Cause) -> ! {
    update(|n| n.rebooting(cause));
    FreeRtos::delay_ms(300);
    unsafe { sys::esp_restart() }
}
