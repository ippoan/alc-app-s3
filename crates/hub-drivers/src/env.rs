//! 環境センサー (ENV III) を読み、測定値を HTTPS で送る。Wi-Fi / LAN のどちらでもよい。
//!
//! 換算・送信待ち・本文・返事の解釈は [`alc_hub_core::env`] (ホストでテスト済み)。
//! ここは I2C と HTTP と時間の管理だけを持つ。
//!
//! # 流れ
//!
//! [`SAMPLE_INTERVAL_MS`] ごとに測って送信待ちへ積み、IP があれば
//! `POST <送り先>/v1/measurements` へまとめて送る (鍵は Authorization: Bearer)。
//! 受理されるまで消さないので、圏外の間の測定も後で届く。
//!
//! # 更新 (Wi-Fi OTA)
//!
//! 受理の返事に更新の URL があれば [`crate::ota::spawn_update`] へ渡す。新しい版は
//! **測定が 1 回受理されたら確定**し、IP があるのに 10 分受理されなければ前の版へ戻す
//! (判定は ws_uplink と同じ [`ota_guard`])。更新中は [`OTA_REPORT_MS`] ごとに進み具合を、
//! 失敗したら理由を送る。
//!
//! # Wi-Fi の入れ替え
//!
//! 次の Wi-Fi ([`WifiOffer`]) は、送信の返事か USB の `ENV WIFI` で届く。**その回線で送信が
//! 受理されたときだけ保存**し、だめなら元の Wi-Fi に戻る — 遠隔で間違えても手の届かない
//! 端末にしない。元の Wi-Fi が無い (最初の 1 回) ときだけは、IP が取れたら保存する。
//!
//! | イベント | 意味 |
//! |---|---|
//! | `EVT ENV_SENSOR sht30=<0\|1> qmp6988=<0\|1> id=<個体\|->` | 見つかったセンサー (変わったときだけ) |
//! | `EVT ENV_SENT <件数> left=<残り>` | 受理された |
//! | `EVT ENV_WIFI rev=<番号> ok=<0\|1>` | 次の Wi-Fi を試した結果 (SSID は出さない) |
//! | `EVT ENV_NG <理由>` | 送れなかった (理由が変わったときだけ。鍵は出さない) |

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use alc_hub_core::env::{
    qmp6988_fingerprint, sht30_parse, sht30_serial, Backlog, Identity, OtaState, Qmp6988Calib,
    Reading, Reply, SensorId, WifiOffer, QMP6988_ADDRS, QMP6988_ID,
    QMP6988_REG_CALIB, QMP6988_REG_DATA, QMP6988_REG_ID, QMP6988_REG_RESET, QMP6988_SETUP,
    SHT30_ADDR, SHT30_MEASURE, SHT30_READ_SERIAL,
};
use alc_hub_core::uplink::{ota_guard, OtaGuard};
use alc_hub_common::settings::Settings;
use alc_hub_common::status::{now_ms, SharedStatus};
use alc_hub_common::{config, evtlog};
use alc_hub_wifi::wifi::Wifi;
use anyhow::Result;
use esp_idf_svc::hal::delay::FreeRtos;
use esp_idf_svc::hal::i2c::I2cDriver;
use esp_idf_svc::http::Method;

/// 測って送る間隔
const SAMPLE_INTERVAL_MS: u64 = 60_000;
/// 送信待ちの上限 (1 分間隔で 24 時間分)
const BACKLOG_CAPACITY: usize = 24 * 60;
/// 1 回の送信に載せる件数
const BATCH: usize = 50;
/// 送れなかったあと、次に試すまでの間隔
const RETRY_MS: u64 = 30_000;
/// 更新中に進み具合を送る間隔 (送信も TLS を張るので、取得の邪魔にならない程度に空ける)
const OTA_REPORT_MS: u64 = 5_000;
const TICK_MS: u32 = 500;
/// I2C の 1 回の待ち [tick] (`CONFIG_FREERTOS_HZ=1000` で 100ms)
const I2C_TICKS: u32 = 100;

/// 直近の状態 (`STATUS` 用)
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub reading: Reading,
    /// 送信待ちの件数
    pub queued: usize,
    /// 起動してから受理された件数
    pub sent: u32,
}

/// 計測・送信のスレッドへの口
#[derive(Clone)]
pub struct Handle {
    pub snapshot: Arc<Mutex<Snapshot>>,
    /// 本体の MAC (小文字 hex 12 桁)
    pub mac: String,
    wifi_tx: Sender<WifiOffer>,
}

impl Handle {
    /// 次の Wi-Fi を試させる (USB の `ENV WIFI`)。結果は `EVT ENV_WIFI`
    pub fn offer_wifi(&self, offer: WifiOffer) {
        let _ = self.wifi_tx.send(offer);
    }
}

/// 計測と送信のスレッドを起動する。`boot` は起動ごとに違う番号 ([`Identity::boot`])
pub fn start(
    i2c: I2cDriver<'static>,
    wifi: Wifi,
    status: SharedStatus,
    settings: Settings,
    boot: u32,
) -> Result<Handle> {
    let (wifi_tx, wifi_rx) = channel();
    let id = Identity {
        mac: mac_hex(),
        boot,
        version: config::firmware_version_full(),
        slot: crate::ota::running_slot(),
    };
    let handle = Handle {
        snapshot: Arc::default(),
        mac: id.mac.clone(),
        wifi_tx,
    };
    let uplink = Uplink {
        backlog: Backlog::new(BACKLOG_CAPACITY),
        id,
        wifi,
        status,
        settings,
        snapshot: Arc::clone(&handle.snapshot),
        last_error: String::new(),
        wifi_result: None,
        last_wifi: None,
        ota: Arc::default(),
    };
    // TLS のハンドシェイクが載る。NVS と otadata に書くので内部RAM (name_next)
    crate::task::name_next(c"env");
    std::thread::Builder::new()
        .name("env".into())
        .stack_size(20 * 1024)
        .spawn(move || uplink.run(Sensor::new(i2c), &wifi_rx))?;
    Ok(handle)
}

struct Uplink {
    backlog: Backlog,
    id: Identity,
    wifi: Wifi,
    status: SharedStatus,
    settings: Settings,
    snapshot: Arc<Mutex<Snapshot>>,
    /// 直近の送信の失敗の理由。空なら成功
    last_error: String,
    /// まだサーバーに伝えていない Wi-Fi の結果 (番号, 使えたか)
    wifi_result: Option<(u32, bool)>,
    /// 最後に試した番号と結果。同じものがまた届いたら、試さずに結果を言い直す
    /// (2 つの道から届く・USB の先の画面が結果を聞き逃した)
    last_wifi: Option<(u32, bool)>,
    /// 更新の進み具合 (書くのは OTA のスレッド)。失敗は伝えたら消す
    ota: Arc<Mutex<Option<OtaState>>>,
}

impl Uplink {
    fn run(mut self, mut sensor: Sensor, wifi_rx: &Receiver<WifiOffer>) {
        let mut ota_pending = crate::ota::running_app_pending();
        let mut accepted = false;
        let mut next_sample = 0;
        let mut next_send = 0;

        loop {
            FreeRtos::delay_ms(TICK_MS);
            let now = now_ms();

            if now >= next_sample {
                // 1 回目のあとだけ間隔を起動ごとに変える — 停電の復帰などで何台も同時に
                // 起動しても、送る時刻がそろったままにならない
                next_sample = now
                    + if next_sample == 0 {
                        u64::from(self.id.boot) % SAMPLE_INTERVAL_MS
                    } else {
                        SAMPLE_INTERVAL_MS
                    };
                let reading = sensor.read();
                if !reading.is_empty() {
                    self.backlog.push(now, reading);
                }
                if let Ok(mut s) = self.snapshot.lock() {
                    s.reading = reading;
                    s.queued = self.backlog.len();
                }
                // 測れなくても送る (版の報告と指示の受け取りのため)。失敗直後の待ちは崩さない
                if self.last_error.is_empty() {
                    next_send = now;
                }
            }

            let (has_ip, updating) = self.status.lock().map_or((false, false), |s| {
                (
                    !s.wifi_ip.is_empty() || !s.lan_ip.is_empty(),
                    s.ota_active,
                )
            });

            if ota_pending {
                let paired = self.settings.env_token().is_some();
                let guard = ota_guard(ota_pending, paired, has_ip, accepted, now);
                if matches!(guard, OtaGuard::Rollback) {
                    // 戻せれば再起動して帰らない。帰ってきたら (戻し先が無い) 確定する
                    let why = format!("env_{}", self.last_error);
                    crate::ota::rollback_ota(&self.settings, &why, "測定が受理されない", || {});
                }
                if accepted || !matches!(guard, OtaGuard::Nothing) {
                    crate::ota::confirm_running_app_if_pending();
                    ota_pending = false;
                }
            }

            if updating {
                if has_ip && now >= next_send {
                    // 指示は受けない (サーバーも更新中の端末には配らない)
                    let _ = self.send();
                    next_send = now_ms() + OTA_REPORT_MS;
                }
                continue;
            }
            let mut offer = wifi_rx.try_recv().ok();
            if offer.is_none() && has_ip && now >= next_send {
                match self.send() {
                    Some(reply) => {
                        accepted = true;
                        // 残りがあれば続けて送る。無ければ次の測定まで待つ
                        next_send = if self.backlog.is_empty() { u64::MAX } else { now };
                        offer = reply.wifi;
                        if let Some(url) = reply.ota_url {
                            // 今の版で受理された = 動いている版。書き込みの前に確定しておく
                            crate::ota::confirm_running_app_if_pending();
                            ota_pending = false;
                            // 0% を先に置く — 別スレッドが ota_active を立てる前に送っても、
                            // サーバーが重ねて配らない
                            if let Ok(mut ota) = self.ota.lock() {
                                *ota = Some(OtaState::Percent(0));
                            }
                            next_send = now + OTA_REPORT_MS;
                            let ota = Arc::clone(&self.ota);
                            let sink: crate::ota::ProgressSink = Arc::new(move |payload| {
                                if let (Some(state), Ok(mut ota)) =
                                    (OtaState::from_progress(&payload), ota.lock())
                                {
                                    *ota = Some(state);
                                }
                            });
                            crate::ota::spawn_update(url, self.status.clone(), Some(sink));
                            continue; // Wi-Fi は次の返事でまた届く
                        }
                    }
                    None => next_send = now + RETRY_MS,
                }
            }
            if let Some(offer) = offer {
                let ok = match self.last_wifi {
                    Some((rev, ok)) if rev == offer.rev => ok,
                    _ => self.try_wifi(&offer),
                };
                self.last_wifi = Some((offer.rev, ok));
                self.wifi_result = self.last_wifi;
                evtlog::emit(&format!("EVT ENV_WIFI rev={} ok={}", offer.rev, u8::from(ok)));
                next_send = now_ms(); // 結果を伝える
            }
        }
    }

    /// 送信待ちの先頭から 1 回送る。受理されたら返事を返す
    fn send(&mut self) -> Option<Reply> {
        let Some(token) = self.settings.env_token() else {
            self.note_error("no_token");
            return None;
        };
        let base = self.settings.env_url();
        let result = self.wifi_result;
        let ota = self.ota.lock().ok().and_then(|o| o.clone());
        let (body, count) =
            self.backlog
                .body(BATCH, now_ms(), &self.id, result, ota.as_ref());
        let url = format!("{base}/v1/measurements");
        match crate::http::request(Method::Post, &url, Some(&token), Some(&body)) {
            Ok((200, reply)) => {
                self.last_error.clear();
                self.wifi_result = None;
                if matches!(ota, Some(OtaState::Failed(_))) {
                    if let Ok(mut o) = self.ota.lock() {
                        *o = None;
                    }
                }
                self.backlog.ack(count);
                let left = self.backlog.len();
                evtlog::emit(&format!("EVT ENV_SENT {count} left={left}"));
                if let Ok(mut s) = self.snapshot.lock() {
                    s.queued = left;
                    s.sent += count as u32;
                }
                Some(Reply::parse(&reply, &base))
            }
            Ok((code, _)) => {
                self.note_error(&format!("http_{code}"));
                None
            }
            Err(e) => {
                log::warn!("env: 送信失敗: {e:#}");
                self.note_error("connect");
                None
            }
        }
    }

    /// 次の Wi-Fi を試し、送信が受理されたら保存して true。だめなら元の Wi-Fi に戻る
    fn try_wifi(&mut self, offer: &WifiOffer) -> bool {
        let new = &offer.wifi;
        let old = self.settings.wifi_credentials();
        let connected = match self.wifi.connect_with_diagnosis(&new.ssid, &new.password) {
            Ok(_) => true,
            Err(reason) => {
                // SSID を含むのでリングに残る evtlog には出さない
                println!("EVT ENV_WIFI_REASON {reason}");
                false
            }
        };
        let ok = connected && (0..3).any(|_| self.send().is_some());
        if ok || (connected && old.is_none()) {
            if let Err(e) = self.settings.set_wifi_credentials(&new.ssid, &new.password) {
                log::error!("env: Wi-Fi 設定の保存失敗: {e:?}");
            }
        } else if let Some((ssid, password)) = old {
            if self.wifi.connect(&ssid, &password).is_err() {
                self.wifi.mark_disconnected(); // あとは keepalive が元の設定でつなぎ直す
            }
        } else {
            self.wifi.mark_disconnected();
        }
        ok
    }

    /// 理由が変わったときだけイベントに出す
    fn note_error(&mut self, reason: &str) {
        if self.last_error != reason {
            self.last_error = reason.to_string();
            evtlog::emit(&format!("EVT ENV_NG {reason}"));
        }
    }
}

/// 本体の MAC (小文字 hex 12 桁)
fn mac_hex() -> String {
    let mut mac = [0u8; 6];
    unsafe { esp_idf_svc::sys::esp_efuse_mac_get_default(mac.as_mut_ptr()) };
    mac.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Copy)]
struct Qmp {
    addr: u8,
    calib: Qmp6988Calib,
    fingerprint: u32,
}

/// ENV III。どちらの石も「見つからなければ次の測定でまた探す」— 抜き挿しで戻る
struct Sensor {
    i2c: I2cDriver<'static>,
    qmp: Option<Qmp>,
    /// いま付いている個体。温度・湿度が読めなくなったら忘れる
    id: Option<SensorId>,
    /// 最後にイベントへ出した (SHT30 の有無, QMP6988 の有無, 個体)
    reported: Option<(bool, bool, Option<SensorId>)>,
}

impl Sensor {
    fn new(i2c: I2cDriver<'static>) -> Self {
        Self {
            i2c,
            qmp: None,
            id: None,
            reported: None,
        }
    }

    fn read(&mut self) -> Reading {
        let sht = self.read_sht30();
        let pressure_hpa = self.read_qmp6988();
        self.id = sht.and_then(|_| {
            let serial = self.read_sht30_serial();
            SensorId::select(self.id, serial, self.qmp.map(|q| q.fingerprint))
        });
        let found = (sht.is_some(), self.qmp.is_some(), self.id);
        if self.reported != Some(found) {
            self.reported = Some(found);
            evtlog::emit(&format!(
                "EVT ENV_SENSOR sht30={} qmp6988={} id={}",
                u8::from(found.0),
                u8::from(found.1),
                found.2.map_or_else(|| "-".to_string(), SensorId::label)
            ));
        }
        Reading {
            temperature_c: sht.map(|v| v.0),
            humidity_pct: sht.map(|v| v.1),
            pressure_hpa,
            sensor: self.id,
        }
    }

    /// 番号は毎回読む — 次の測定までの間に差し替わっても気づく
    fn read_sht30_serial(&mut self) -> Option<u32> {
        self.i2c.write(SHT30_ADDR, &SHT30_READ_SERIAL, I2C_TICKS).ok()?;
        FreeRtos::delay_ms(2); // 資料の待ちは 1ms
        let mut raw = [0u8; 6];
        self.i2c.read(SHT30_ADDR, &mut raw, I2C_TICKS).ok()?;
        sht30_serial(&raw)
    }

    fn read_sht30(&mut self) -> Option<(f32, f32)> {
        self.i2c.write(SHT30_ADDR, &SHT30_MEASURE, I2C_TICKS).ok()?;
        FreeRtos::delay_ms(20); // 測定は最長 15.5ms
        let mut raw = [0u8; 6];
        self.i2c.read(SHT30_ADDR, &mut raw, I2C_TICKS).ok()?;
        sht30_parse(&raw)
    }

    fn read_qmp6988(&mut self) -> Option<f32> {
        if self.qmp.is_none() {
            self.qmp = QMP6988_ADDRS.iter().find_map(|&a| self.init_qmp6988(a));
        }
        let Qmp { addr, calib, .. } = self.qmp?;
        let mut raw = [0u8; 6];
        let hpa = self
            .read_reg(addr, QMP6988_REG_DATA, &mut raw)
            .and_then(|()| calib.pressure_hpa(&raw));
        if hpa.is_none() {
            // 抜けたか、差し替わって測定が止まっている (電源が切れると設定が消える)。次は初期化からやり直す
            self.qmp = None;
        }
        hpa
    }

    fn init_qmp6988(&mut self, addr: u8) -> Option<Qmp> {
        let mut chip = [0u8; 1];
        self.read_reg(addr, QMP6988_REG_ID, &mut chip)?;
        if chip[0] != QMP6988_ID {
            return None;
        }
        // リセットの直後は応答しないことがあるので、この 2 行の失敗は見ない
        let _ = self.i2c.write(addr, &[QMP6988_REG_RESET, 0xE6], I2C_TICKS);
        FreeRtos::delay_ms(20);
        let _ = self.i2c.write(addr, &[QMP6988_REG_RESET, 0x00], I2C_TICKS);
        FreeRtos::delay_ms(20);
        let mut raw = [0u8; 25];
        self.read_reg(addr, QMP6988_REG_CALIB, &mut raw)?;
        for (reg, value) in QMP6988_SETUP {
            self.i2c.write(addr, &[reg, value], I2C_TICKS).ok()?;
        }
        FreeRtos::delay_ms(200); // 最初の測定と IIR の立ち上がり
        Some(Qmp {
            addr,
            calib: Qmp6988Calib::parse(&raw),
            fingerprint: qmp6988_fingerprint(&raw),
        })
    }

    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> Option<()> {
        self.i2c.write_read(addr, &[reg], buf, I2C_TICKS).ok()
    }
}
