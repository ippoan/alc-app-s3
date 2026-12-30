//! 自分の判断での再起動の判定と、その理由の引き継ぎ (純粋ロジック、Refs ippoan/alc-app#1324)。
//!
//! 端末は 2 つの理由で自分から再起動する ([`Cause`])。どちらも副作用 (`.noinit` の読み書き・
//! `esp_restart`) は `alc_hub_drivers::self_reboot` が持ち、ここは判定だけを持つ:
//!
//! - PC からの合図 (`HB …`) が途切れた — [`SilenceWatch`]
//! - カードの読み取りループが止まった — [`NfcStallGate`] (止まったかの判定は
//!   [`crate::nfc_stall`])。部品が壊れて毎回止まる機体が再起動し続けないよう、続けて
//!   [`MAX_NFC_STALL_REBOOTS`] 回までにする
//!
//! 処理が止まったときの再起動 (task WDT) は理由を残せないので、ここには出てこない
//! (`reset=task_wdt cause=-` になる)。
//!
//! 再起動の理由と回数は [`Note`] で次の起動へ渡し、`EVT BOOT_REPORT` ([`report_line`]) で名乗る。

use crate::crashlog::reset_reason_name;
use crate::protocol::{parse_line, HostCommand};

/// 合図が途切れてから再起動するまでの時間 (ms)。警告音はその間ずっと鳴っている
pub const SILENCE_REBOOT_MS: u64 = 5 * 60_000;

/// カードの読み取りが止まったことによる再起動を、続けて行う上限
pub const MAX_NFC_STALL_REBOOTS: u8 = 3;

/// カードの読み取りがこれだけ続けて動いたら、再起動の回数を 0 に戻す (ms)
pub const NFC_HEALTHY_MS: u64 = 10 * 60_000;

/// "RBOT" — [`Note`] が前の起動から保持されているかの判定 magic
const NOTE_MAGIC: u32 = 0x5242_4f54;

/// `esp_reset_reason()` の電源投入
const RESET_POWERON: i32 = 1;

/// 端末が自分の判断で再起動した理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Cause {
    /// PC からの合図が途切れた
    UsbSilence = 1,
    /// カードの読み取りループが止まった
    NfcStall = 2,
}

/// 再起動を越えて `.noinit` に残す記録。電源断の後はゴミなので、必ず [`Note::on_boot`] を通す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Note {
    magic: u32,
    /// [`Cause`] の値 (0 = 自分の判断の再起動ではない)
    cause: u8,
    /// カードの読み取りが止まって再起動した、続けての回数
    nfc_stalls: u8,
}

impl Note {
    /// 何も残っていない記録
    pub const EMPTY: Self = Self {
        magic: NOTE_MAGIC,
        cause: 0,
        nfc_stalls: 0,
    };

    /// 起動時に 1 回通す。前の起動が残した理由 (`EVT BOOT_REPORT` の `cause=`) を取り出し、
    /// この起動で使う記録 (理由は消し、回数は引き継ぐ) を返す。
    /// 電源の入れ直しと、magic の合わないゴミは空から始める
    pub fn on_boot(self, reset_code: i32) -> (&'static str, Self) {
        if self.magic != NOTE_MAGIC || reset_code == RESET_POWERON {
            return ("-", Self::EMPTY);
        }
        let cause = match self.cause {
            1 => "usb_silence",
            2 => "nfc_stall",
            _ => "-",
        };
        (cause, Self { cause: 0, ..self })
    }

    /// これから `cause` で再起動することを書いた記録
    pub fn rebooting(self, cause: Cause) -> Self {
        let stalled = u8::from(cause == Cause::NfcStall);
        Self {
            cause: cause as u8,
            nfc_stalls: self.nfc_stalls.saturating_add(stalled),
            ..self
        }
    }

    /// 読み取りが続けて動いたので、回数を 0 に戻した記録
    pub fn nfc_healthy(self) -> Self {
        Self {
            nfc_stalls: 0,
            ..self
        }
    }

    /// カードの読み取りが止まって再起動した、続けての回数
    pub fn nfc_stalls(self) -> u8 {
        self.nfc_stalls
    }
}

/// 合図が途切れて [`SILENCE_REBOOT_MS`] たったかの判定
#[derive(Debug, Default)]
pub struct SilenceWatch {
    /// 再起動してはいけない処理 (OTA・指静脈の撮影や登録) を最後に見た時刻
    busy_at: u64,
}

impl SilenceWatch {
    /// `true` なら再起動する。
    ///
    /// - `silence_from` — 合図の途切れを数え始める時刻
    ///   ([`crate::alarm::AlarmMonitor::silence_from`])。`None` (この起動でまだ合図を受けていない /
    ///   `HB OFF` で解いた) なら再起動しない。再起動した後もこの状態から始まるので、
    ///   PC が居ないまま繰り返すことは無い
    /// - `busy` — 再起動してはいけない処理の最中か。明けた直後に再起動しないよう、終わってから数え直す
    ///   (シリアル OTA の受信中は合図の行を受けられない)
    pub fn due(&mut self, now_ms: u64, silence_from: Option<u64>, busy: bool) -> bool {
        if busy {
            self.busy_at = now_ms;
        }
        silence_from.is_some_and(|from| now_ms >= from.max(self.busy_at) + SILENCE_REBOOT_MS)
    }
}

/// [`NfcStallGate::step`] の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NfcStep {
    /// 何もしない
    Nothing,
    /// 続けて動いたので回数を 0 に戻す
    ClearCount,
    /// 再起動する
    Reboot,
    /// 上限に達したので再起動をやめて動き続ける (止まるごとに 1 回だけ返す)
    GiveUp,
}

/// カードの読み取りが止まったときに、再起動するか諦めるかの判定
#[derive(Debug, Default)]
pub struct NfcStallGate {
    /// 続けて動いている区間の始まり (`None` = 止まっている / まだ見ていない)
    healthy_from: Option<u64>,
    gave_up: bool,
}

impl NfcStallGate {
    /// 見張りの 1 周ごとに呼ぶ。`stalls` は [`Note::nfc_stalls`]
    pub fn step(&mut self, now_ms: u64, stalled: bool, stalls: u8) -> NfcStep {
        if stalled {
            self.healthy_from = None;
            if stalls < MAX_NFC_STALL_REBOOTS {
                return NfcStep::Reboot;
            }
            if self.gave_up {
                return NfcStep::Nothing;
            }
            self.gave_up = true;
            return NfcStep::GiveUp;
        }
        self.gave_up = false;
        let from = *self.healthy_from.get_or_insert(now_ms);
        if stalls > 0 && now_ms.saturating_sub(from) >= NFC_HEALTHY_MS {
            return NfcStep::ClearCount;
        }
        NfcStep::Nothing
    }
}

/// 起動の報告の行。`seq` は `Settings::next_boot_id()` (保存に失敗した起動は 0)、
/// `cause` は [`Note::on_boot`] の値
pub fn report_line(seq: u32, reset_code: i32, cause: &str) -> String {
    format!(
        "EVT BOOT_REPORT seq={seq} reset={} cause={cause}",
        reset_reason_name(reset_code)
    )
}

/// PC から届いたこの行を合図に、起動の報告を出してよいか。
///
/// `STATUS` / `DEVICE` はポートを開いた直後の機種の判定だけで送られ、その間に出した行は画面の記録に
/// 載らないので待つ。解釈できない行 (開いた直後のゴミ) でも出さない
pub fn triggers_report(line: &str) -> bool {
    matches!(parse_line(line, 0), Ok(Some(cmd))
        if !matches!(cmd, HostCommand::Status | HostCommand::Device))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SW: i32 = 3;
    const USB: i32 = 11;

    #[test]
    fn note_carries_the_cause_once() {
        let note = Note::EMPTY.rebooting(Cause::UsbSilence);
        let (cause, next) = note.on_boot(SW);
        assert_eq!(cause, "usb_silence");
        // 次の起動 (人が抜き差しした等) には残らない
        assert_eq!(next.on_boot(USB), ("-", Note::EMPTY));
    }

    #[test]
    fn nfc_stalls_accumulate_over_reboots() {
        let mut note = Note::EMPTY;
        for n in 1..=3 {
            let (cause, next) = note.rebooting(Cause::NfcStall).on_boot(SW);
            assert_eq!(cause, "nfc_stall");
            assert_eq!(next.nfc_stalls(), n);
            note = next;
        }
        // 別の理由の再起動では増えも消えもしない
        let (_, note) = note.rebooting(Cause::UsbSilence).on_boot(SW);
        assert_eq!(note.nfc_stalls(), 3);
        assert_eq!(note.on_boot(USB).1.nfc_stalls(), 3);
        assert_eq!(note.nfc_healthy().nfc_stalls(), 0);
    }

    #[test]
    fn power_on_and_garbage_start_empty() {
        let note = Note::EMPTY.rebooting(Cause::NfcStall);
        assert_eq!(note.on_boot(RESET_POWERON), ("-", Note::EMPTY));
        let garbage = Note {
            magic: 0xdead_beef,
            cause: 2,
            nfc_stalls: 200,
        };
        assert_eq!(garbage.on_boot(SW), ("-", Note::EMPTY));
    }

    #[test]
    fn silence_reboots_five_minutes_after_the_last_heartbeat() {
        let mut w = SilenceWatch::default();
        let last = 1_000;
        assert!(!w.due(last + SILENCE_REBOOT_MS - 1, Some(last), false));
        assert!(w.due(last + SILENCE_REBOOT_MS, Some(last), false));
    }

    #[test]
    fn silence_never_reboots_without_a_heartbeat() {
        let mut w = SilenceWatch::default();
        assert!(!w.due(u64::MAX / 2, None, false));
    }

    #[test]
    fn silence_counts_again_after_busy() {
        let mut w = SilenceWatch::default();
        let end = 10 * SILENCE_REBOOT_MS;
        assert!(!w.due(end, Some(1_000), true));
        // 明けた直後には再起動しない
        assert!(!w.due(end + 50, Some(1_000), false));
        assert!(w.due(end + SILENCE_REBOOT_MS, Some(1_000), false));
    }

    #[test]
    fn nfc_stall_reboots_up_to_the_limit_then_gives_up_once() {
        let mut g = NfcStallGate::default();
        for stalls in 0..MAX_NFC_STALL_REBOOTS {
            assert_eq!(g.step(1_000, true, stalls), NfcStep::Reboot);
        }
        assert_eq!(g.step(2_000, true, MAX_NFC_STALL_REBOOTS), NfcStep::GiveUp);
        assert_eq!(g.step(3_000, true, MAX_NFC_STALL_REBOOTS), NfcStep::Nothing);
        // 動き出してまた止まったら、もう 1 回だけ知らせる
        assert_eq!(g.step(4_000, false, MAX_NFC_STALL_REBOOTS), NfcStep::Nothing);
        assert_eq!(g.step(5_000, true, MAX_NFC_STALL_REBOOTS), NfcStep::GiveUp);
    }

    #[test]
    fn nfc_count_clears_after_ten_healthy_minutes() {
        let mut g = NfcStallGate::default();
        assert_eq!(g.step(1_000, false, 2), NfcStep::Nothing);
        assert_eq!(g.step(NFC_HEALTHY_MS + 999, false, 2), NfcStep::Nothing);
        assert_eq!(g.step(NFC_HEALTHY_MS + 1_000, false, 2), NfcStep::ClearCount);
        // 0 なら何度も書きに行かない
        assert_eq!(g.step(NFC_HEALTHY_MS + 2_000, false, 0), NfcStep::Nothing);
    }

    #[test]
    fn nfc_healthy_run_restarts_after_a_stall() {
        let mut g = NfcStallGate::default();
        g.step(1_000, false, MAX_NFC_STALL_REBOOTS);
        g.step(500_000, true, MAX_NFC_STALL_REBOOTS);
        g.step(510_000, false, MAX_NFC_STALL_REBOOTS);
        let after = NFC_HEALTHY_MS + 1_000;
        assert_eq!(g.step(after, false, MAX_NFC_STALL_REBOOTS), NfcStep::Nothing);
        assert_eq!(
            g.step(510_000 + NFC_HEALTHY_MS, false, MAX_NFC_STALL_REBOOTS),
            NfcStep::ClearCount
        );
    }

    #[test]
    fn report_line_shape() {
        assert_eq!(
            report_line(42, SW, "usb_silence"),
            "EVT BOOT_REPORT seq=42 reset=sw cause=usb_silence"
        );
        assert_eq!(
            report_line(0, 6, "-"),
            "EVT BOOT_REPORT seq=0 reset=task_wdt cause=-"
        );
    }

    #[test]
    fn report_waits_for_a_line_other_than_the_model_probe() {
        for line in ["", "STATUS", "DEVICE", "\u{fffd}x"] {
            assert!(!triggers_report(line), "{line:?}");
        }
        for line in ["HB OK", "PING", "VEIN FINGER?"] {
            assert!(triggers_report(line), "{line:?}");
        }
    }
}
