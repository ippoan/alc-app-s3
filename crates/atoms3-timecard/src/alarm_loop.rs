//! Vein Base を警告デバイスとして使うときの配線 (`vein` feature)。
//!
//! **判定はここに書かない。** 沈黙・NG・呼び出しの状態機械は `alc_hub_core::alarm`、
//! 音とリングへの記録は `alc_hub_drivers::alarm` で、VoiceS3R (`atoms3-alarm`) と
//! CoreS3 と同じ関数を通る。ここがやるのは判定器の生成と、50ms ごとの `tick` と
//! 本体ボタンの読みだけ (main.rs 冒頭の「警告デバイスを兼ねる」節)。

use std::sync::{mpsc::Sender, Arc, Mutex};

use alc_hub_common::{status::now_ms, wdt};
use alc_hub_core::alarm::{self as alarm_core, AlarmMonitor, SharedMonitor, SILENCE_MS};
use alc_hub_core::self_reboot::{Cause, SilenceWatch};
use alc_hub_drivers::{alarm, self_reboot, speaker::Sound, vein};
use anyhow::Result;
use esp_idf_svc::hal::{
    delay::FreeRtos,
    gpio::{Gpio41, PinDriver, Pull},
};

/// 鳴動ループの周期。VoiceS3R・CoreS3 と同じ 50ms
const TICK_MS: u32 = 50;

/// ボタンの読みが何サンプル続いたら確定とみなすか (50ms × 3 = 150ms、VoiceS3R と同じ)
const BUTTON_DEBOUNCE_SAMPLES: u8 = 3;

/// 判定器を作る。**武装方式** (`with_boot_grace(None)`) — 初回 heartbeat まで鳴らない。
/// USB/JTAG 起因の reset で前回が武装済みなら武装済みで戻す (CoreS3 と同じ分岐、#194)。
///
/// **それ以外の理由の起動では、武装の印も消す** (Refs ippoan/alc-app#1324) — 残すと、自分での
/// 再起動 (sw / task_wdt) の後に次の USB/JTAG reset が来たとき武装済みに戻り、PC が居ないまま
/// 鳴り続ける
pub fn new_monitor(reset_code: i32) -> SharedMonitor {
    let monitor = if alc_hub_core::crashlog::is_usb_serial_reset(reset_code)
        && alarm::restore_armed_flag()
    {
        alc_hub_common::evtlog::emit(&format!("EVT ALARM_RESTORED reset={reset_code}"));
        AlarmMonitor::with_boot_grace(Some(SILENCE_MS))
    } else {
        if !alc_hub_core::crashlog::is_usb_serial_reset(reset_code) {
            alarm::clear_armed_flag();
        }
        AlarmMonitor::with_boot_grace(None)
    };
    Arc::new(Mutex::new(monitor))
}

/// 鳴動ループを立てる。main のループは 100ms で回り UiCommand の読み捨てを持つので、
/// 別スレッドにする (CoreS3 と同じ形)。
///
/// `emit_lines = false` — Vein のポートへ `EVT ALARM` を出さない。状態は `STATUS` の
/// `ALARM=…` で渡す (console.rs)
///
/// # 自分での再起動 (Refs ippoan/alc-app#1324)
///
/// - **処理が止まったとき**: このスレッドを task WDT で見張る (60 秒 + panic、sdkconfig.defaults)。
///   ここは 50ms ごとに回り、待つのは短い lock と、短い時間で諦める USB の書き込みだけなので、
///   60 秒止まるのは端末ごと固まったときだけ。main のループは見ない (NFC が空回りで固まると
///   main も飢え、回数に上限の無い再起動になる)。OTA の間は `OtaWdtPause` が外す
/// - **PC からの合図が途切れたとき**: 最後の合図から 5 分 (`alc_hub_core::self_reboot::SilenceWatch`)。
///   それまでは今までどおり鳴る。OTA と、指静脈の依頼を処理している間はしない
pub fn start(
    monitor: SharedMonitor,
    vein: vein::Link,
    speaker: Option<Sender<Sound>>,
    button_pin: Gpio41<'static>,
) -> Result<()> {
    // 本体ボタン G41 (active-low)。内部プルアップは `input` の第 2 引数で入れる
    let button = PinDriver::input(button_pin, Pull::Up)?;
    alc_hub_drivers::task::name_next(c"alarm");
    std::thread::Builder::new()
        .name("alarm".into())
        .stack_size(4 * 1024)
        .spawn(move || {
            let mut raw_pressed = false;
            let mut streak: u8 = 0;
            let mut pressed = false;
            let mut silence = SilenceWatch::default();
            wdt::subscribe_current_as_ui();
            loop {
                FreeRtos::delay_ms(TICK_MS);
                // OTA の間は見張りから外れていて、feed すると IDF が毎回エラーをログに出す
                let ota = wdt::ui_paused();
                if !ota {
                    wdt::feed();
                }
                let now = now_ms();

                // デバウンス: 同じ読みが続いたときだけ確定を動かす (VoiceS3R と同じ)
                let level = button.is_low();
                if level == raw_pressed {
                    streak = streak.saturating_add(1);
                } else {
                    raw_pressed = level;
                    streak = 1;
                }
                let mut button_edge = false;
                if streak >= BUTTON_DEBOUNCE_SAMPLES && pressed != raw_pressed {
                    pressed = raw_pressed;
                    button_edge = pressed;
                }

                // lock 失敗 (コンソールスレッドが panic した) なら判定は進められない。
                // ログだけ残してループは回し続ける
                let mut actions = Vec::new();
                let mut silence_from = None;
                match monitor.lock() {
                    Ok(mut m) => {
                        if button_edge {
                            let pressed = m.on_button(now);
                            // 着信で鳴っていたのを止めた = IT点呼 の着信に出る合図をブラウザへ
                            // (Vein Base は `EVT ALARM` を出さないので、この 1 行だけ。シリアルだけで
                            // リングには残さない — 人を特定する値は無いが、合図はその場限りのため)
                            if alarm_core::is_call_answer(&pressed) {
                                println!("{}", alarm_core::CALL_BUTTON_LINE);
                            }
                            actions.extend(pressed);
                        }
                        actions.extend(m.tick(now));
                        silence_from = m.silence_from();
                    }
                    Err(e) => log::error!("alarm: monitor の lock に失敗: {e}"),
                }
                alarm::run_actions(actions, &speaker, false);
                if silence.due(now, silence_from, ota || vein.is_busy()) {
                    alc_hub_common::evtlog::emit("EVT USB_SILENCE_REBOOT");
                    self_reboot::reboot(Cause::UsbSilence);
                }
            }
        })?;
    Ok(())
}
