//! 警告デバイス (Atom VoiceS3R) の鳴動判定 — **沈黙を異常とみなす** (issue #135)。
//!
//! 点呼キオスク (ブラウザ) が USB CDC で 3 秒ごとに「正常」を送り、**途切れたら
//! 端末が自分の判断で鳴る**。ブラウザが「鳴れ」と命令する形にしないのが設計の要:
//! 命令駆動だとブラウザ / PC が落ちたときに命令が来ず沈黙する = **一番危ない
//! ケースで鳴らない**。沈黙を異常とみなせば、ブラウザのクラッシュ・タブを閉じた・
//! PC のフリーズを**同じ形で**拾える (plan/standing-devices.md §4.1)。
//!
//! ここは純粋ロジックだけを持ち、音を出す・行を書き出す副作用は firmware 側が
//! [`Action`] を受けて行う。時刻は呼び出し側が単調増加のミリ秒 (ESP-IDF の
//! `esp_timer_get_time() / 1000` 相当) で渡す。
//!
//! ```text
//!            HB OK が届き続ける                 10 秒 無音 / HB NG / call=1
//!   ┌──────────────────────────┐        ┌──────────────────────────────┐
//!   │                          ▼        │                              ▼
//!  Idle ──abnormal──▶ Alarming ──ボタン──▶ Muted ──!abnormal──▶ Idle (PlayResolved)
//!         (即 1 回)   call / ng:  1.8 秒ごとに   ▲          │  5 秒ごとに PlayMutedTick
//!                                 PlayAlert (3 連) └──ボタン──┘  (短い単発)
//!                     silence:    5 秒ごとに
//!                                 PlaySilenceTick (短い 2 連)
//! ```
//!
//! **鳴動中の音は理由で変える** — 沈黙 (`Cause::Silence` = USB が抜けた / ブラウザを
//! 閉じた / 運行管理者タブから離れた) は [`SILENCE_TICK_MS`] ごとの短い 2 連
//! ([`Action::PlaySilenceTick`])、着信 (`Cause::Call`) と NG は [`ALERT_PERIOD_MS`]
//! ごとの 3 連 ([`Action::PlayAlert`]) のまま。人を呼ぶ音は強いままにし、
//! 「繋がっていない」は 5 秒に 1 回程度でよいというユーザー要望 (2026-09-09、
//! 運行管理者 PC での実機確認後)。音の種類が変わった瞬間 (沈黙中に着信が来た等) は
//! 周期を待たずに新しい音を 1 回出し、周期をそこから引き直す。
//!
//! **ボタンはトグル** — 鳴動中に押すと黙り、黙っているあいだにもう一度押すと
//! 鳴動へ戻る。黙らせているあいだも [`MUTED_TICK_MS`] ごとに
//! [`Action::PlayMutedTick`] を出す。**完全な無音にはしない** — 異常が続いて
//! いることを忘れられるため (2026-09-09 の実機確認でのユーザー要望)。
//!
//! **意図した reload では鳴らさない** (issue #192) — ブラウザはページを再読み込みする
//! 直前に `HB OK grace=45` を送る。`grace=<秒>` 付きの heartbeat は**その 1 回だけ**
//! 次の沈黙判定の締切を `last_hb_at + grace 秒` に置き換える。次の heartbeat
//! (grace 無し) が来れば通常の [`SILENCE_MS`] に戻り、猶予中に来なければ締切で
//! 従来どおり `Cause::Silence`。音・周期・起動猶予 ([`BOOT_GRACE_MS`]) は変えない。

use std::sync::{Arc, Mutex};

/// 鳴動判定の共有ハンドル。**音を出すループ (firmware) / heartbeat の受け手
/// (ホストコンソール) / 画面のタップ**の 3 者で共有する。ロックして現在時刻と
/// ともに渡す手続きは `alc_hub_drivers::alarm` 側 (単調時刻 `now_ms` は
/// esp-idf に触るため、ホストでテストするこのクレートには置けない)
pub type SharedMonitor = Arc<Mutex<AlarmMonitor>>;

/// 最後の heartbeat からこれだけ間が空いたら沈黙 = 異常とみなす。
/// キオスク側の送信間隔は 3 秒 (背面タブの `setInterval` スロットルは 1 秒までなので
/// 3 秒間隔なら間に合う) で、その 3 回ぶんの余裕を見た初期値 (plan §4.1)
pub const SILENCE_MS: u64 = 10_000;

/// 起動直後の猶予。**一度も heartbeat を受け取っていない**あいだはこの時間まで
/// 鳴らさない。USB を挿してブラウザを開くまでの間にいきなり鳴るのを避ける。
///
/// これを使うのは**猶予つきで武装する機 (VoiceS3R)** だけ。据置ハブ (CoreS3) は
/// [`AlarmMonitor::with_boot_grace(None)`](AlarmMonitor::with_boot_grace) で
/// **初回 heartbeat を受けるまで鳴らない**側に倒す — キオスク PWA を繋がない
/// 設置 (ハブ単体) では猶予方式だと 30 秒後から鳴り続けるため (issue #187)
pub const BOOT_GRACE_MS: u64 = 30_000;

/// 鳴動中に警告音を出し直す周期。**繰り返しはこのモニタが刻む** — 再生スレッド側で
/// ループを作ると再生中にボタン停止を受け取れず、止めたのに鳴り続ける
pub const ALERT_PERIOD_MS: u64 = 1_800;

/// 状態が変わらなくてもホストへ `EVT ALARM` を出し直す周期 (ブラウザのバナー用)。
/// ブラウザは遷移イベントを取りこぼしても、次のこれで現在値に追いつける
pub const BANNER_MS: u64 = 5_000;

/// ボタンで黙らせているあいだ、短い合図 ([`Action::PlayMutedTick`]) を出す周期。
/// **完全な無音にすると異常が続いていることを忘れられる** — 実機で鳴らした
/// ユーザーの要望 (2026-09-09)。鳴動の周期 (`ALERT_PERIOD_MS`) より長く取り、
/// 「鳴っている」ではなく「まだ直っていない」と伝わる間隔にしてある。
/// 5 秒では沈黙の 2 連 ([`SILENCE_TICK_MS`]) と同じ間隔で「止まらない」と聞こえたので、
/// 60 秒に延ばした (2026-10-30、Vein Base の実機確認でのユーザーの要望)
pub const MUTED_TICK_MS: u64 = 60_000;

/// 沈黙 (heartbeat が来ない = USB 抜け / ブラウザを閉じた / 運行管理者タブから離れた)
/// で鳴動中に短い 2 連 ([`Action::PlaySilenceTick`]) を出す周期。
/// 「S3 と Windows が繋がっていない」ときの警告は **5 秒に 1 回程度でいい**という
/// ユーザー要望 (2026-09-09、運行管理者 PC での実機確認後)。着信 / NG の 3 連
/// (`ALERT_PERIOD_MS`) はそのまま — 人を呼ぶ音は強いままにする
pub const SILENCE_TICK_MS: u64 = 5_000;

/// `HB NG` に理由ラベルが付いていなかったときに使う既定の理由。
/// `cause=ng:` のように空で出すと行の文法 (`ng:<reason>`) が崩れるため
pub const DEFAULT_NG_REASON: &str = "unspecified";

/// 着信で鳴っていたのを本体のボタンで止めた合図の行 (Vein Base だけが出す)。
///
/// Vein Base は `EVT ALARM` を出さない (ブラウザがその行で機種を見分けるため。
/// `docs/console-protocol.md` §3)。そのままだと、ブラウザは「着信中にボタンを押した」
/// (= IT点呼 の着信に出る) を知れない。VoiceS3R ではブラウザが `EVT ALARM` の
/// alarming/call → muted/call の遷移で数えているので、同じ瞬間にこの 1 行を出す
/// ([`is_call_answer`])。**名前を `EVT ALARM` で始めない** (同じ理由)
pub const CALL_BUTTON_LINE: &str = "EVT CALL_BUTTON";

/// [`AlarmMonitor::on_button`] の結果が「着信で鳴っていたのを黙らせた」か。
/// 判定は VoiceS3R の行をブラウザが数える条件 (muted/call への遷移) と同じ
pub fn is_call_answer(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Emit(line) if line == "EVT ALARM state=muted cause=call"))
}

/// firmware 側が実行する副作用
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// 警告音を 1 回鳴らす (`Sound::Alert` = 3000Hz 200ms ×3)
    PlayAlert,
    /// 「直った」合図を鳴らす (`Sound::AlertResolved` = 1200Hz 150ms ×1)。
    /// **ボタンで止めたときには鳴らさない** — ボタンなら異常は続いているので
    /// 人が見に行く必要があり、状態解消なら放置でよい。この区別を現場で音だけで
    /// つけるための合図 (plan/standing-devices.md §2.1)
    PlayResolved,
    /// 黙らせているあいだの短い合図 (`Sound::MutedTick` = 3000Hz 60ms ×1)。
    /// [`MUTED_TICK_MS`] ごとに出る。**3 連の警告音と紛れないよう 1 発だけ** —
    /// 鳴動へ戻すのはボタンだけで、これは「まだ直っていない」ことを思い出させる
    /// ための最小限の合図 (plan/standing-devices.md §4.4)
    PlayMutedTick,
    /// 沈黙で鳴動中の短い 2 連 (`Sound::SilenceTick` = 3000Hz 60ms ×2)。
    /// [`SILENCE_TICK_MS`] ごとに出る。**Muted の単発 ([`Self::PlayMutedTick`]) と
    /// 聞き分けられるよう 2 連**、着信 / NG の 3 連 ([`Self::PlayAlert`]) より弱い音
    PlaySilenceTick,
    /// この行をホスト (キオスク) へ書き出す (`EVT ALARM state=... cause=...`)
    Emit(String),
}

/// [`Action::Emit`] の行から、状態か理由が変わったときだけ crashlog リング用の
/// 短い行 (`ALARM <state>/<cause>`) を返す (#215)。
///
/// `Emit` は遷移のたびに加えて [`BANNER_MS`] ごとにも同じ行が出るので、そのまま
/// リングへ入れると 4 KB を押し流す。`EVT ` を付けないのは、CoreS3 がこの行を
/// シリアルに出さない (ブラウザが `EVT ALARM` を見ると CoreS3 を別機種と判定する)
/// 約束をリングの側でも崩さないため
#[derive(Debug, Default)]
pub struct TransitionLog {
    last: Option<String>,
}

impl TransitionLog {
    pub const fn new() -> Self {
        Self { last: None }
    }

    /// `EVT ALARM state=<s> cause=<c>` を受け、前回と違えば `ALARM <s>/<c>`。
    /// 形の違う行は `None`
    pub fn on_emit(&mut self, line: &str) -> Option<String> {
        let rest = line.strip_prefix("EVT ALARM state=")?;
        let (state, cause) = rest.split_once(" cause=")?;
        let note = format!("ALARM {state}/{cause}");
        if self.last.as_deref() == Some(note.as_str()) {
            return None;
        }
        self.last = Some(note.clone());
        Some(note)
    }
}

#[cfg(test)]
mod transition_tests {
    use super::*;

    #[test]
    fn notes_only_changes() {
        let mut t = TransitionLog::new();
        assert_eq!(
            t.on_emit("EVT ALARM state=idle cause=none").as_deref(),
            Some("ALARM idle/none")
        );
        // BANNER_MS ごとの同じ行は入れない
        assert_eq!(t.on_emit("EVT ALARM state=idle cause=none"), None);
        assert_eq!(
            t.on_emit("EVT ALARM state=alarming cause=silence").as_deref(),
            Some("ALARM alarming/silence")
        );
        assert_eq!(
            t.on_emit("EVT ALARM state=alarming cause=ng:offline").as_deref(),
            Some("ALARM alarming/ng:offline")
        );
    }

    #[test]
    fn ignores_other_lines() {
        let mut t = TransitionLog::default();
        assert_eq!(t.on_emit("EVT BOOT reset=usb (11)"), None);
        assert_eq!(t.on_emit("EVT ALARM state=idle"), None);
    }
}

/// 鳴っている理由。**優先は silence > call > ng** — 沈黙はキオスク自身の申告が
/// 当てにならない状態なので、同時に成立していたら沈黙を表に出す
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// 異常なし
    None,
    /// heartbeat が途切れた (ブラウザのクラッシュ・タブを閉じた・PC のフリーズ・USB 抜け)
    Silence,
    /// 点呼の呼び出しが来ている (`HB ... call=1`。plan §4.2 の案 B)
    Call,
    /// キオスクが異常を自覚している (`HB NG <reason>`)
    Ng(String),
}

impl Cause {
    /// 行プロトコルに載せる形 (`none` / `silence` / `call` / `ng:<reason>`)
    pub fn label(&self) -> String {
        match self {
            Self::None => "none".to_string(),
            Self::Silence => "silence".to_string(),
            Self::Call => "call".to_string(),
            Self::Ng(reason) => format!("ng:{reason}"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum State {
    Idle,
    Alarming { next_beep_at: u64 },
    /// `next_muted_tick_at` = 次に短い合図を出す時刻。バナー (`BANNER_MS`) とは
    /// 独立に刻む — バナーは emit のたびに引き直されるので合図の間隔に使えない
    Muted { next_muted_tick_at: u64 },
}

impl State {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Alarming { .. } => "alarming",
            Self::Muted { .. } => "muted",
        }
    }
}

/// heartbeat の受信と鳴動状態の管理
#[derive(Debug, Clone)]
pub struct AlarmMonitor {
    state: State,
    /// 最後に heartbeat を受けた時刻。`None` = 起動後まだ一度も受けていない
    last_hb_at: Option<u64>,
    /// 一度も heartbeat を受けていないときに沈黙とみなすまでの猶予。
    /// `None` = **初回 heartbeat を受けるまで沈黙警告を出さない** (武装方式)
    boot_grace_ms: Option<u64>,
    /// `HB … grace=<秒>` で広げた**次の沈黙判定の締切** (絶対時刻 ms)。
    /// `Some` のあいだは [`SILENCE_MS`] の代わりにこれで判定し、次の heartbeat
    /// (grace 無し) で `None` に戻る (issue #192)
    silence_deadline_override: Option<u64>,
    /// 画面タップ ([`AlarmMonitor::request_button`]) の予約。次の
    /// [`AlarmMonitor::tick`] が消費する
    button_pending: bool,
    hb_ok: bool,
    hb_reason: Option<String>,
    hb_call: bool,
    /// 直近に `Emit` した cause (変化の検出用)
    last_cause: Cause,
    next_banner_at: u64,
}

impl Default for AlarmMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl AlarmMonitor {
    /// 起動猶予つき ([`BOOT_GRACE_MS`]) の既定構成。**据置ハブ (CoreS3) は
    /// これではなく [`Self::with_boot_grace(None)`](Self::with_boot_grace)**
    pub fn new() -> Self {
        Self::with_boot_grace(Some(BOOT_GRACE_MS))
    }

    /// 起動猶予を指定して作る。
    ///
    /// - `Some(ms)` — 一度も heartbeat が来なくても、起動から `ms` 経てば
    ///   沈黙 = 異常とみなす (VoiceS3R。USB を挿したら鳴るのが正しい機)
    /// - `None` — **初回 heartbeat を受けるまで沈黙警告を出さない** (CoreS3。
    ///   キオスク PWA を繋がない設置でも一度も鳴らない = 武装方式、issue #187)
    ///
    /// どちらでも**武装後の判定は同じ** ([`SILENCE_MS`] の途絶で `Cause::Silence`)。
    /// モードで分岐を増やさないのは、鳴り方が 2 通りに割れないようにするため
    pub fn with_boot_grace(boot_grace_ms: Option<u64>) -> Self {
        Self {
            state: State::Idle,
            last_hb_at: None,
            boot_grace_ms,
            silence_deadline_override: None,
            button_pending: false,
            // 未受信のあいだは「正常」に倒しておく。この間の異常判定は
            // 起動猶予 (boot_grace_ms) の沈黙だけが担う
            hb_ok: true,
            hb_reason: None,
            hb_call: false,
            last_cause: Cause::None,
            next_banner_at: BANNER_MS,
        }
    }

    /// heartbeat を 1 行受け取る (`HB OK` / `HB NG <reason>` / 末尾 `call=0|1`)。
    /// **状態遷移はここでは起こさない** — 次の [`Self::tick`] でまとめて判定する
    pub fn on_heartbeat(&mut self, now_ms: u64, ok: bool, reason: Option<&str>, call: bool) {
        self.on_heartbeat_with_grace(now_ms, ok, reason, call, None);
    }

    /// [`Self::on_heartbeat`] の `grace=<秒>` つき (issue #192)。
    ///
    /// `grace` が `Some(秒)` なら**この 1 回だけ**次の沈黙判定の締切を
    /// `now_ms + 秒` に置く (ブラウザが意図した reload の直前に送る。再接続まで
    /// 鳴らさない)。`None` なら締切の上書きを消し、通常の [`SILENCE_MS`] に戻る。
    /// 鳴動中 / 黙らせ中に来ても扱いは同じ — 「heartbeat が来た」ので次の
    /// [`Self::tick`] で解消し、そのまま猶予に入る
    pub fn on_heartbeat_with_grace(
        &mut self,
        now_ms: u64,
        ok: bool,
        reason: Option<&str>,
        call: bool,
        grace: Option<u16>,
    ) {
        self.last_hb_at = Some(now_ms);
        self.hb_ok = ok;
        self.hb_reason = reason.map(|s| s.to_string());
        self.hb_call = call;
        self.silence_deadline_override = grace.map(|secs| now_ms + u64::from(secs) * 1_000);
    }

    /// 監視停止 (`HB OFF`)。**次の heartbeat まで鳴らない**未武装に戻す —
    /// [`Self::with_boot_grace(None)`](Self::with_boot_grace) と同じ判定になり、
    /// 起動猶予も捨てる (VoiceS3R でも猶予切れで鳴り直さない)。鳴動中・黙らせ中でも
    /// 即 Idle にする。解除の合図音は出さない (人が止めたので「直った」ではない)
    pub fn disarm(&mut self) {
        self.state = State::Idle;
        self.last_hb_at = None;
        self.boot_grace_ms = None;
        self.silence_deadline_override = None;
        self.button_pending = false;
        self.hb_ok = true;
        self.hb_reason = None;
        self.hb_call = false;
    }

    /// 本体ボタン (VoiceS3R は G41) が押された。**トグル** — 鳴動中なら黙らせ、
    /// 黙らせているあいだに押されたら鳴動へ戻す。
    ///
    /// 黙らせるときは**音を鳴らさない** (「直った」合図と紛れさせないため)。
    /// 鳴動へ戻すときは押した手応えを兼ねて即 1 回鳴らし (音と周期は理由で選ぶ —
    /// `alarm_sound`)、次の周期を `now + 周期` に置く (Idle → Alarming と同じ入り方)。
    /// Idle での押下は何も起こさない
    pub fn on_button(&mut self, now_ms: u64) -> Vec<Action> {
        let mut out = Vec::new();
        match self.state {
            State::Alarming { .. } => {
                self.state = State::Muted {
                    next_muted_tick_at: now_ms + MUTED_TICK_MS,
                };
                let cause = self.cause_at(now_ms);
                self.emit(now_ms, &cause, &mut out);
            }
            State::Muted { .. } => {
                let cause = self.cause_at(now_ms);
                let (sound, period) = alarm_sound(&cause);
                self.state = State::Alarming {
                    next_beep_at: now_ms + period,
                };
                out.push(sound);
                self.emit(now_ms, &cause, &mut out);
            }
            State::Idle => {}
        }
        out
    }

    /// 画面タップ (CoreS3) を押下として**予約**する。**鳴動中だけ**受け付け、
    /// 受け付けたら `true` (= そのタップは警告に消費されたので、呼び出し側は
    /// 画面の通常操作へ渡さない)。それ以外は `false` で素通しする。
    ///
    /// ★ **黙らせている最中 (Muted) のタップは受け付けない** — VoiceS3R の
    /// 物理ボタン ([`Self::on_button`]) と違い、CoreS3 は画面が主操作系なので、
    /// 黙らせたあと heartbeat が戻るまで**メニュー操作を全部奪ってしまう**。
    /// Muted の解消は heartbeat の再開だけに任せる (issue #187)。
    ///
    /// **トグルと音は次の [`Self::tick`] で起こる** — 画面スレッドはスピーカーの
    /// 送信口を持たないので、ここで [`Self::on_button`] を呼ぶと戻り値の
    /// [`Action`] を鳴らす相手が居ない。予約にしておけば、鳴動ループが
    /// VoiceS3R と同じ 1 か所で音を出せる
    pub fn request_button(&mut self) -> bool {
        if !matches!(self.state, State::Alarming { .. }) {
            return false;
        }
        self.button_pending = true;
        true
    }

    /// 時間を進めて副作用を取り出す。firmware 側から短い周期で呼ぶ
    pub fn tick(&mut self, now_ms: u64) -> Vec<Action> {
        let mut out = Vec::new();
        // 画面タップの予約をここで消費する。押下 → tick の順は VoiceS3R の
        // 鳴動ループ (on_button の結果に tick の結果を継ぐ) と同じ
        if std::mem::take(&mut self.button_pending) {
            out.extend(self.on_button(now_ms));
        }
        let cause = self.cause_at(now_ms);
        let abnormal = !matches!(cause, Cause::None);
        match self.state {
            State::Idle => {
                if abnormal {
                    let (sound, period) = alarm_sound(&cause);
                    self.state = State::Alarming {
                        next_beep_at: now_ms + period,
                    };
                    out.push(sound);
                    self.emit(now_ms, &cause, &mut out);
                }
            }
            State::Alarming { next_beep_at } => {
                if abnormal {
                    let (sound, period) = alarm_sound(&cause);
                    if sound != alarm_sound(&self.last_cause).0 {
                        // 音の種類が変わった (沈黙 ⇄ 着信 / NG)。周期を待たずに
                        // 新しい音を 1 回出し、周期をここから引き直す — 沈黙中に
                        // 着信が来たら 5 秒待たずに 3 連へ切り替わる
                        out.push(sound);
                        self.state = State::Alarming {
                            next_beep_at: now_ms + period,
                        };
                    } else if now_ms >= next_beep_at {
                        out.push(sound);
                        self.state = State::Alarming {
                            next_beep_at: next_beep_at + period,
                        };
                    }
                    // 同じ種類の音のまま理由だけ変わった (ng の reason 等) なら
                    // 鳴らし直さないが、ホストへは伝える
                    if cause != self.last_cause {
                        self.emit(now_ms, &cause, &mut out);
                    }
                } else {
                    self.resolve(now_ms, &cause, &mut out);
                }
            }
            // ボタンで黙らせた後。3 連の鳴動には戻さない (人が認識済みなので
            // cause が変わっても鳴らし直さない) が、**完全な無音にもしない** —
            // MUTED_TICK_MS ごとに短い合図を出し、異常が続いていることを
            // 思い出させる (2026-09-09 の実機確認での要望。plan §4.4)。
            // 鳴動へ戻すのはボタンだけ (on_button のトグル)
            State::Muted { next_muted_tick_at } => {
                if abnormal {
                    if now_ms >= next_muted_tick_at {
                        out.push(Action::PlayMutedTick);
                        self.state = State::Muted {
                            next_muted_tick_at: next_muted_tick_at + MUTED_TICK_MS,
                        };
                    }
                } else {
                    self.resolve(now_ms, &cause, &mut out);
                }
            }
        }
        if now_ms >= self.next_banner_at {
            let cause = self.cause_at(now_ms);
            self.emit(now_ms, &cause, &mut out);
        }
        out
    }

    /// `STATUS` への応答行。**呼び出し側が末尾に ` VER=<firmware_version_full()>` を
    /// 足して返すこと** (バージョンは hub-common 側にあり、このクレートからは見えない)。
    /// 先頭 2 トークン `STATUS alarm` は**ブラウザ側が機種を識別する目印**なので変えない
    /// — CoreS3 と VoiceS3R は USB の VID/PID が同一で記述子では見分けられない
    ///
    /// `HB … grace=<秒>` の猶予中だけ末尾に ` grace_left_ms=<残り>` が付く (issue #192)
    pub fn status_line(&self, now_ms: u64) -> String {
        let mut line = format!(
            "STATUS alarm state={} cause={} hb_age_ms={}",
            self.state.label(),
            self.cause_at(now_ms).label(),
            self.hb_age_label(now_ms),
        );
        let grace_left = self.grace_left_ms(now_ms);
        if grace_left > 0 {
            line.push_str(&format!(" grace_left_ms={grace_left}"));
        }
        line
    }

    /// **自前の `STATUS` 行を持つ機 (CoreS3)** が行末に足す 1 トークン
    /// (`ALARM=<state>/<cause>/<hb_age_ms>/<grace_left_ms>`。4 番目は
    /// `HB … grace=<秒>` の猶予の残り、猶予外は `0` — issue #192)。
    ///
    /// ★ CoreS3 は [`Self::status_line`] を使わないこと — ブラウザ側
    /// (`useCoreS3Serial` の `classify()`) は行頭 `STATUS alarm` と `EVT ALARM` を
    /// 「警告デバイス = 別機種」と判定し、**CoreS3 のポートを reject する**。
    /// 行頭 `STATUS LAN=… …` のまま末尾に足せば、どちらの判定にも
    /// 触らずに鳴動状態を渡せる (issue #187)
    pub fn status_field(&self, now_ms: u64) -> String {
        format!(
            "ALARM={}/{}/{}/{}",
            self.state.label(),
            self.cause_at(now_ms).label(),
            self.hb_age_label(now_ms),
            self.grace_left_ms(now_ms),
        )
    }

    /// `HB … grace=<秒>` で広げた締切までの残り ms。猶予外 (上書き無し / 締切を
    /// 過ぎた) は `0`
    fn grace_left_ms(&self, now_ms: u64) -> u64 {
        self.silence_deadline_override
            .map_or(0, |deadline| deadline.saturating_sub(now_ms))
    }

    /// 合図の途切れを数え始める時刻 (自分での再起動の判定に使う、[`crate::self_reboot::SilenceWatch`])。
    /// 最後の heartbeat、`grace=<秒>` 付きならその猶予の終わり。
    /// この起動でまだ受けていない / `HB OFF` で解いたなら `None`
    pub fn silence_from(&self) -> Option<u64> {
        self.last_hb_at
            .map(|t| self.silence_deadline_override.unwrap_or(t))
    }

    /// 最後の heartbeat からの経過 ms。一度も受けていなければ `-`
    fn hb_age_label(&self, now_ms: u64) -> String {
        match self.last_hb_at {
            Some(t) => now_ms.saturating_sub(t).to_string(),
            None => "-".to_string(),
        }
    }

    /// 異常が解消したときの共通処理 (鳴動中でもボタンで黙らせた後でも同じ)
    fn resolve(&mut self, now_ms: u64, cause: &Cause, out: &mut Vec<Action>) {
        self.state = State::Idle;
        out.push(Action::PlayResolved);
        self.emit(now_ms, cause, out);
    }

    fn emit(&mut self, now_ms: u64, cause: &Cause, out: &mut Vec<Action>) {
        self.last_cause = cause.clone();
        self.next_banner_at = now_ms + BANNER_MS;
        out.push(Action::Emit(format!(
            "EVT ALARM state={} cause={}",
            self.state.label(),
            cause.label(),
        )));
    }

    /// 今の時刻での異常の有無と理由
    fn cause_at(&self, now_ms: u64) -> Cause {
        let silence = match self.last_hb_at {
            // 一度も受けていないうちは起動猶予いっぱいまで待つ。猶予が `None`
            // (武装方式) なら**初回 heartbeat が来るまで沈黙とみなさない**
            None => match self.boot_grace_ms {
                Some(grace) => now_ms >= grace,
                None => false,
            },
            // 締切は通常 `last_hb_at + SILENCE_MS`。`HB … grace=<秒>` を受けた直後の
            // 1 回だけ `last_hb_at + grace` に置き換わる (issue #192)
            Some(t) => now_ms >= self.silence_deadline_override.unwrap_or(t + SILENCE_MS),
        };
        if silence {
            return Cause::Silence;
        }
        if self.hb_call {
            return Cause::Call;
        }
        if !self.hb_ok {
            let reason = self
                .hb_reason
                .clone()
                .unwrap_or_else(|| DEFAULT_NG_REASON.to_string());
            return Cause::Ng(reason);
        }
        Cause::None
    }
}

/// 鳴動中に出す音とその周期を理由で選ぶ。沈黙は短い 2 連を [`SILENCE_TICK_MS`]
/// ごと、着信 / NG は 3 連を [`ALERT_PERIOD_MS`] ごと。`Cause::None` は鳴動中には
/// 来ない (先に `resolve` へ落ちる) が、来ても 3 連側に倒す
fn alarm_sound(cause: &Cause) -> (Action, u64) {
    match cause {
        Cause::Silence => (Action::PlaySilenceTick, SILENCE_TICK_MS),
        Cause::Call | Cause::Ng(_) | Cause::None => (Action::PlayAlert, ALERT_PERIOD_MS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emit(state: &str, cause: &str) -> Action {
        Action::Emit(format!("EVT ALARM state={state} cause={cause}"))
    }

    /// 音の Action だけ (バナーの `Emit` は時刻の重なり方で混ざるので外す)
    fn sounds(actions: Vec<Action>) -> Vec<Action> {
        actions
            .into_iter()
            .filter(|a| !matches!(a, Action::Emit(_)))
            .collect()
    }

    #[test]
    fn boot_grace_delays_the_first_silence_alarm() {
        let mut m = AlarmMonitor::new();
        // 起動直後は一度も heartbeat が無くても鳴らない
        assert_eq!(m.tick(0), vec![]);
        // 猶予中でもバナーは出る (ブラウザ側が現在値に追いつけるように)
        assert_eq!(m.tick(BOOT_GRACE_MS - 1), vec![emit("idle", "none")]);
        assert_eq!(
            m.status_line(BOOT_GRACE_MS - 1),
            "STATUS alarm state=idle cause=none hb_age_ms=-"
        );
        // 猶予を過ぎても届かなければ沈黙 = 異常 (沈黙は短い 2 連から)
        assert_eq!(
            m.tick(BOOT_GRACE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        assert_eq!(
            m.status_line(BOOT_GRACE_MS),
            "STATUS alarm state=alarming cause=silence hb_age_ms=-"
        );
    }

    #[test]
    fn silence_from_follows_heartbeat_grace_and_disarm() {
        // 起動猶予つき (USB/JTAG reset で武装を戻した形) でも、受けるまでは数えない
        let mut m = AlarmMonitor::with_boot_grace(Some(SILENCE_MS));
        assert_eq!(m.silence_from(), None);
        m.on_heartbeat(1_000, true, None, false);
        assert_eq!(m.silence_from(), Some(1_000));
        m.on_heartbeat_with_grace(2_000, true, None, false, Some(45));
        assert_eq!(m.silence_from(), Some(47_000));
        m.on_heartbeat(3_000, true, None, false);
        assert_eq!(m.silence_from(), Some(3_000));
        m.disarm();
        assert_eq!(m.silence_from(), None);
    }

    #[test]
    fn disarm_stops_the_alarm_until_the_next_heartbeat() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(1_000, true, None, false);
        let t = 1_000 + SILENCE_MS;
        assert_eq!(
            m.tick(t),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 鳴動中でも即 Idle。解除の合図音は出さない
        m.disarm();
        assert_eq!(
            m.status_line(t),
            "STATUS alarm state=idle cause=none hb_age_ms=-"
        );
        // 起動猶予も捨てるので、いくら待っても鳴らない (出るのはバナーだけ)
        assert_eq!(m.tick(t + BOOT_GRACE_MS * 10), vec![emit("idle", "none")]);
        // 次の heartbeat で武装し直し、途切れればまた鳴る
        let hb = t + BOOT_GRACE_MS * 10;
        m.on_heartbeat(hb, true, None, false);
        assert_eq!(
            m.tick(hb + SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
    }

    #[test]
    fn disarm_drops_the_pending_tap() {
        let mut m = AlarmMonitor::with_boot_grace(None);
        m.on_heartbeat(0, false, Some("serial"), true);
        m.tick(0);
        assert!(m.request_button());
        m.disarm();
        // 予約していたタップも捨てる (Idle で on_button が走らない)
        assert_eq!(m.tick(1), vec![]);
        assert!(!m.request_button());
    }

    #[test]
    fn silence_alarms_repeats_and_resolves() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(1_000, true, None, false);
        assert_eq!(m.tick(1_000), vec![]);
        assert_eq!(
            m.status_line(4_000),
            "STATUS alarm state=idle cause=none hb_age_ms=3000"
        );
        // 10 秒に 1ms 足りないうちは鳴らない (出るのはバナーだけ)
        assert_eq!(m.tick(1_000 + SILENCE_MS - 1), vec![emit("idle", "none")]);
        assert_eq!(
            m.tick(1_000 + SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 沈黙は 5 秒周期。3 連の周期 (1.8 秒) では鳴らし直さない
        assert_eq!(m.tick(1_000 + SILENCE_MS + ALERT_PERIOD_MS), vec![]);
        // 1ms 足りないうちは出ない (バナーは emit の 5 秒後なので同時に来る)
        assert_eq!(m.tick(1_000 + SILENCE_MS + SILENCE_TICK_MS - 1), vec![]);
        // 周期が来たら短い 2 連 (cause は変わっていないので EVT はバナーぶんだけ)
        assert_eq!(
            m.tick(1_000 + SILENCE_MS + SILENCE_TICK_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // heartbeat が戻ったら「直った」合図
        m.on_heartbeat(17_000, true, None, false);
        assert_eq!(
            m.tick(17_000),
            vec![Action::PlayResolved, emit("idle", "none")]
        );
    }

    #[test]
    fn ng_reason_change_is_reported_without_re_ringing() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, false, Some("serial"), false);
        assert_eq!(
            m.tick(0),
            vec![Action::PlayAlert, emit("alarming", "ng:serial")]
        );
        m.on_heartbeat(500, false, Some("nfc_bridge"), false);
        assert_eq!(m.tick(500), vec![emit("alarming", "ng:nfc_bridge")]);
    }

    #[test]
    fn ng_without_reason_falls_back_to_a_grammar_safe_label() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, false, None, false);
        assert_eq!(
            m.status_line(0),
            "STATUS alarm state=idle cause=ng:unspecified hb_age_ms=0"
        );
    }

    #[test]
    fn cause_priority_is_silence_then_call_then_ng() {
        let mut m = AlarmMonitor::new();
        // NG と call が同時なら call
        m.on_heartbeat(0, false, Some("serial"), true);
        assert_eq!(
            m.status_line(0),
            "STATUS alarm state=idle cause=call hb_age_ms=0"
        );
        // 沈黙が成立したら silence が勝つ (キオスクの自己申告は当てにならない)
        assert_eq!(
            m.status_line(SILENCE_MS),
            "STATUS alarm state=idle cause=silence hb_age_ms=10000"
        );
    }

    #[test]
    fn button_mutes_until_the_cause_is_gone() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, true);
        assert_eq!(m.tick(0), vec![Action::PlayAlert, emit("alarming", "call")]);
        // ボタンは黙らせるだけ (音は鳴らさない)
        assert_eq!(m.on_button(100), vec![emit("muted", "call")]);
        assert_eq!(
            m.status_line(200),
            "STATUS alarm state=muted cause=call hb_age_ms=200"
        );
        // 鳴動周期が来ても 3 連は鳴らない
        assert_eq!(m.tick(ALERT_PERIOD_MS + 200), vec![]);
        // 人が認識済みなので、理由が変わっても鳴らし直さない
        m.on_heartbeat(2_500, false, Some("serial"), false);
        assert_eq!(m.tick(2_500), vec![]);
        // 解消したときだけ「直った」合図が鳴る
        m.on_heartbeat(3_000, true, None, false);
        assert_eq!(
            m.tick(3_000),
            vec![Action::PlayResolved, emit("idle", "none")]
        );
        // 解消したら短い合図も止まる (Muted のカウンタは持ち越さない)
        m.on_heartbeat(3_000 + MUTED_TICK_MS, true, None, false);
        assert_eq!(m.tick(3_000 + MUTED_TICK_MS), vec![emit("idle", "none")]);
    }

    #[test]
    fn muted_beeps_a_short_reminder_every_muted_tick() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, true);
        assert_eq!(m.tick(0), vec![Action::PlayAlert, emit("alarming", "call")]);
        assert_eq!(m.on_button(0), vec![emit("muted", "call")]);
        // 1ms 足りないうちは出ない (バナーは BANNER_MS ごとに出るので音だけ見る)
        m.on_heartbeat(MUTED_TICK_MS - 1, true, None, true);
        assert_eq!(sounds(m.tick(MUTED_TICK_MS - 1)), vec![]);
        m.on_heartbeat(MUTED_TICK_MS, true, None, true);
        assert_eq!(sounds(m.tick(MUTED_TICK_MS)), vec![Action::PlayMutedTick]);
        // 2 回目もその MUTED_TICK_MS 後
        m.on_heartbeat(2 * MUTED_TICK_MS - 1, true, None, true);
        assert_eq!(sounds(m.tick(2 * MUTED_TICK_MS - 1)), vec![]);
        m.on_heartbeat(2 * MUTED_TICK_MS, true, None, true);
        assert_eq!(
            sounds(m.tick(2 * MUTED_TICK_MS)),
            vec![Action::PlayMutedTick]
        );
    }

    #[test]
    fn muted_tick_is_longer_than_the_silence_tick() {
        // 黙らせ中の合図が沈黙の 2 連と同じ間隔だと「止まらない」と聞こえる (2026-10-30)
        assert!(MUTED_TICK_MS > SILENCE_TICK_MS);
    }

    #[test]
    fn pressing_the_button_again_restores_the_alarm() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, true);
        assert_eq!(m.tick(0), vec![Action::PlayAlert, emit("alarming", "call")]);
        assert_eq!(m.on_button(0), vec![emit("muted", "call")]);
        // もう一度押すと鳴動へ戻る (即 PlayAlert)
        assert_eq!(
            m.on_button(1_000),
            vec![Action::PlayAlert, emit("alarming", "call")]
        );
        assert_eq!(
            m.status_line(1_000),
            "STATUS alarm state=alarming cause=call hb_age_ms=1000"
        );
        // 戻った後は、黙らせていたときのカウンタが来ても短い合図は出ない
        // (heartbeat は続いている = 沈黙ではなく着信のまま)
        m.on_heartbeat(MUTED_TICK_MS, true, None, true);
        assert_eq!(sounds(m.tick(MUTED_TICK_MS)), vec![Action::PlayAlert]);
    }

    #[test]
    fn button_while_idle_does_nothing() {
        let mut m = AlarmMonitor::new();
        assert_eq!(m.on_button(0), vec![]);
    }

    #[test]
    fn banner_repeats_on_its_own_period() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, false);
        assert_eq!(m.tick(BANNER_MS), vec![emit("idle", "none")]);
        assert_eq!(m.tick(BANNER_MS + 1), vec![]);
        m.on_heartbeat(6_000, true, None, false);
        assert_eq!(m.tick(2 * BANNER_MS), vec![emit("idle", "none")]);
    }

    #[test]
    fn call_keeps_the_triple_beep_on_its_own_period() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, true);
        assert_eq!(m.tick(0), vec![Action::PlayAlert, emit("alarming", "call")]);
        // 着信は 1.8 秒周期の 3 連のまま (人を呼ぶ音は強いまま)
        assert_eq!(m.tick(ALERT_PERIOD_MS - 1), vec![]);
        assert_eq!(m.tick(ALERT_PERIOD_MS), vec![Action::PlayAlert]);
        assert_eq!(m.tick(2 * ALERT_PERIOD_MS), vec![Action::PlayAlert]);
    }

    #[test]
    fn a_call_during_silence_switches_to_the_alert_immediately() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, false);
        assert_eq!(
            m.tick(SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 沈黙中に着信 (HB call=1) が来たら、5 秒待たずに即 3 連へ切り替わる
        let t = SILENCE_MS + 100;
        m.on_heartbeat(t, true, None, true);
        assert_eq!(m.tick(t), vec![Action::PlayAlert, emit("alarming", "call")]);
        // 周期は切り替えた時刻から 1.8 秒で引き直す
        assert_eq!(m.tick(t + ALERT_PERIOD_MS - 1), vec![]);
        assert_eq!(m.tick(t + ALERT_PERIOD_MS), vec![Action::PlayAlert]);
        // 元の沈黙の周期 (SILENCE_MS + 5 秒) が来ても 2 連は出ない (3 連の続きだけ)
        assert_eq!(
            m.tick(SILENCE_MS + SILENCE_TICK_MS),
            vec![Action::PlayAlert]
        );
    }

    #[test]
    fn losing_the_heartbeat_during_a_call_falls_back_to_the_silence_tick() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, true);
        assert_eq!(m.tick(0), vec![Action::PlayAlert, emit("alarming", "call")]);
        assert_eq!(m.tick(ALERT_PERIOD_MS), vec![Action::PlayAlert]);
        // 3 連の周期 (3.6 秒) とバナー (5 秒) が同時に来る
        assert_eq!(
            m.tick(BANNER_MS),
            vec![Action::PlayAlert, emit("alarming", "call")]
        );
        // HB が止まって沈黙が成立したら、次の 3 連を待たずに短い 2 連へ落ちる
        assert_eq!(
            m.tick(SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 以後は 5 秒周期。1.8 秒では鳴らない
        assert_eq!(m.tick(SILENCE_MS + ALERT_PERIOD_MS), vec![]);
        assert_eq!(m.tick(SILENCE_MS + SILENCE_TICK_MS - 1), vec![]);
        assert_eq!(
            m.tick(SILENCE_MS + SILENCE_TICK_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
    }

    #[test]
    fn button_toggle_uses_the_silence_tick_while_silent() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, false);
        assert_eq!(
            m.tick(SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 黙らせるときは音を鳴らさない
        assert_eq!(
            m.on_button(SILENCE_MS + 100),
            vec![emit("muted", "silence")]
        );
        // 黙らせているあいだの合図は単発 (2 連とは別)
        assert_eq!(
            m.tick(SILENCE_MS + 100 + MUTED_TICK_MS),
            vec![Action::PlayMutedTick, emit("muted", "silence")]
        );
        // 鳴動へ戻すときは理由が沈黙なので 2 連から
        let t = SILENCE_MS + 100 + MUTED_TICK_MS + 100;
        assert_eq!(
            m.on_button(t),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        assert_eq!(m.tick(t + SILENCE_TICK_MS - 1), vec![]);
        assert_eq!(
            m.tick(t + SILENCE_TICK_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
    }

    /// 据置ハブ (CoreS3) の武装方式: **一度も heartbeat が来ないうちは鳴らない**。
    /// キオスク PWA を繋がない設置 (ハブ単体) で鳴り続けないための決定 (#187)
    #[test]
    fn without_a_boot_grace_the_first_heartbeat_arms_the_alarm() {
        let mut m = AlarmMonitor::with_boot_grace(None);
        assert_eq!(m.tick(0), vec![]);
        // 起動猶予つきなら鳴っている時刻 (BOOT_GRACE_MS) を過ぎても鳴らない
        assert_eq!(m.tick(BOOT_GRACE_MS), vec![emit("idle", "none")]);
        // 60 秒経っても出るのはバナーだけ (音は 1 度も鳴らない)
        assert_eq!(m.tick(60_000), vec![emit("idle", "none")]);
        assert_eq!(m.status_field(60_000), "ALARM=idle/none/-/0");
    }

    /// 武装後は VoiceS3R と同じ判定 — 初回 heartbeat から 10 秒の途絶で鳴る
    #[test]
    fn after_the_first_heartbeat_silence_alarms_like_the_default() {
        let mut m = AlarmMonitor::with_boot_grace(None);
        m.on_heartbeat(60_000, true, None, false);
        assert_eq!(m.tick(60_000), vec![emit("idle", "none")]);
        // 10 秒に 1ms 足りないうちは鳴らない (出るのはバナーだけ)
        assert_eq!(m.tick(60_000 + SILENCE_MS - 1), vec![emit("idle", "none")]);
        assert_eq!(
            m.tick(60_000 + SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        assert_eq!(
            m.status_field(60_000 + SILENCE_MS),
            "ALARM=alarming/silence/10000/0"
        );
    }

    /// heartbeat が戻れば解消する (武装は解けない = 再び途絶したらまた鳴る)
    #[test]
    fn the_alarm_clears_when_the_heartbeat_comes_back() {
        let mut m = AlarmMonitor::with_boot_grace(None);
        m.on_heartbeat(0, true, None, false);
        assert_eq!(
            m.tick(SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        m.on_heartbeat(SILENCE_MS + 500, true, None, false);
        assert_eq!(
            m.tick(SILENCE_MS + 500),
            vec![Action::PlayResolved, emit("idle", "none")]
        );
        assert_eq!(m.status_field(SILENCE_MS + 500), "ALARM=idle/none/0/0");
        // 一度武装したら解けない: また 10 秒途絶すれば鳴る
        assert_eq!(
            m.tick(SILENCE_MS + 500 + SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
    }

    /// 画面タップ (CoreS3): **鳴動中だけ**受け付け、トグルと音は次の tick で出る。
    /// Muted 中は素通し — 画面が主操作系なので、黙らせたあとメニュー操作を
    /// 奪わないため (issue #187)
    #[test]
    fn a_screen_tap_is_only_taken_while_the_alarm_is_ringing() {
        let mut m = AlarmMonitor::with_boot_grace(None);
        // Idle のタップは受け付けない (画面の通常操作へ素通しする)
        assert!(!m.request_button());
        assert_eq!(m.tick(0), vec![]);
        m.on_heartbeat(0, true, None, false);
        assert_eq!(
            m.tick(SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 鳴動中のタップは受け付け、次の tick で黙る (音は鳴らさない)
        assert!(m.request_button());
        let t = SILENCE_MS + 50;
        assert_eq!(m.tick(t), vec![emit("muted", "silence")]);
        assert_eq!(m.status_field(t), "ALARM=muted/silence/10050/0");
        // 黙らせている最中のタップは受け付けない (画面の通常操作へ素通し)。
        // 鳴動へは戻さず、Muted の短い合図もそのまま続く
        assert!(!m.request_button());
        assert_eq!(
            m.tick(t + MUTED_TICK_MS),
            vec![Action::PlayMutedTick, emit("muted", "silence")]
        );
        // 解消するのは heartbeat が戻ったときだけ
        m.on_heartbeat(t + MUTED_TICK_MS + 10, true, None, false);
        assert_eq!(
            m.tick(t + MUTED_TICK_MS + 10),
            vec![Action::PlayResolved, emit("idle", "none")]
        );
    }

    #[test]
    fn default_is_idle_and_the_types_are_printable() {
        let m = AlarmMonitor::default();
        assert_eq!(
            m.status_line(0),
            "STATUS alarm state=idle cause=none hb_age_ms=-"
        );
        assert!(format!("{:?}", m.clone()).contains("AlarmMonitor"));
        for a in [
            Action::PlayAlert,
            Action::PlayResolved,
            Action::PlayMutedTick,
            Action::PlaySilenceTick,
            Action::Emit("x".into()),
        ] {
            assert!(!format!("{:?}", a.clone()).is_empty());
        }
        for c in [Cause::None, Cause::Silence, Cause::Call] {
            assert!(!format!("{:?}", c.clone()).is_empty());
        }
        assert_eq!(Cause::None.label(), "none");
        assert_eq!(Cause::Silence.label(), "silence");
        assert_eq!(Cause::Call.label(), "call");
        assert_eq!(Cause::Ng("serial".into()).label(), "ng:serial");
    }

    #[test]
    fn a_grace_heartbeat_widens_the_next_silence_deadline_once() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, false);
        // reload の直前にブラウザが送る `HB OK grace=45` (issue #192)
        m.on_heartbeat_with_grace(1_000, true, None, false, Some(45));
        assert_eq!(
            m.status_line(1_000),
            "STATUS alarm state=idle cause=none hb_age_ms=0 grace_left_ms=45000"
        );
        assert_eq!(m.status_field(21_000), "ALARM=idle/none/20000/25000");
        // 通常なら 10 秒で鳴るところ、40 秒沈黙しても鳴らない (出るのはバナーだけ)
        assert_eq!(m.tick(1_000 + SILENCE_MS), vec![emit("idle", "none")]);
        assert_eq!(m.tick(41_000), vec![emit("idle", "none")]);
        // 猶予 (45 秒) を過ぎても届かなければ従来どおり沈黙 = 異常
        assert_eq!(m.tick(45_999), vec![]);
        assert_eq!(
            m.tick(46_000),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 猶予を使い切ったあとは grace_left_ms を出さない (CoreS3 は 0)
        assert_eq!(
            m.status_line(51_000),
            "STATUS alarm state=alarming cause=silence hb_age_ms=50000"
        );
        assert_eq!(m.status_field(51_000), "ALARM=alarming/silence/50000/0");
    }

    #[test]
    fn a_plain_heartbeat_during_the_grace_restores_the_normal_deadline() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat_with_grace(0, true, None, false, Some(45));
        // 再接続して通常の heartbeat が来た — 猶予はここで終わる
        m.on_heartbeat(5_000, true, None, false);
        assert_eq!(m.status_field(5_000), "ALARM=idle/none/0/0");
        // 以後は通常どおり 10 秒で沈黙 (猶予の残りは引き継がない)
        assert_eq!(m.tick(5_000 + SILENCE_MS - 1), vec![emit("idle", "none")]);
        assert_eq!(
            m.tick(5_000 + SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
    }

    #[test]
    fn a_grace_heartbeat_while_alarming_resolves_and_starts_the_grace() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, false);
        assert_eq!(
            m.tick(SILENCE_MS),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
        // 鳴動中に grace 付きが来ても「heartbeat が来た」として解消し、そのまま猶予へ
        m.on_heartbeat_with_grace(12_000, true, None, false, Some(30));
        assert_eq!(
            m.tick(12_000),
            vec![Action::PlayResolved, emit("idle", "none")]
        );
        assert_eq!(
            m.status_line(12_000),
            "STATUS alarm state=idle cause=none hb_age_ms=0 grace_left_ms=30000"
        );
        // 猶予いっぱいまでは鳴らず、締切で沈黙
        assert_eq!(m.tick(41_999), vec![emit("idle", "none")]);
        assert_eq!(
            m.tick(42_000),
            vec![Action::PlaySilenceTick, emit("alarming", "silence")]
        );
    }

    #[test]
    fn a_grace_heartbeat_while_muted_resolves_too() {
        let mut m = AlarmMonitor::new();
        m.on_heartbeat(0, true, None, false);
        m.tick(SILENCE_MS);
        // ボタンで黙らせているあいだに grace 付きが来た
        m.on_button(11_000);
        m.on_heartbeat_with_grace(12_000, true, None, false, Some(20));
        assert_eq!(
            m.tick(12_000),
            vec![Action::PlayResolved, emit("idle", "none")]
        );
        assert_eq!(m.status_field(12_000), "ALARM=idle/none/0/20000");
    }

    #[test]
    fn call_answer_only_when_button_mutes_a_call() {
        // 着信 (call=1) で鳴っているところをボタンで黙らせた → 合図
        let mut m = AlarmMonitor::with_boot_grace(None);
        m.on_heartbeat(0, true, None, true);
        let _ = m.tick(10);
        assert!(is_call_answer(&m.on_button(20)));
        // 黙らせた後の押下 (鳴動へ戻す) は合図ではない
        assert!(!is_call_answer(&m.on_button(30)));
        // 着信でない鳴動 (沈黙) を黙らせても合図ではない
        let mut s = AlarmMonitor::with_boot_grace(None);
        s.on_heartbeat(0, true, None, false);
        let _ = s.tick(SILENCE_MS + 100);
        assert!(!is_call_answer(&s.on_button(SILENCE_MS + 200)));
        // 鳴っていないときの押下は何も起こさない
        let mut idle = AlarmMonitor::with_boot_grace(None);
        assert!(!is_call_answer(&idle.on_button(0)));
        assert!(!CALL_BUTTON_LINE.starts_with("EVT ALARM"));
    }
}
