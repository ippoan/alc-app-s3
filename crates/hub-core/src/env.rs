//! 環境センサー (ENV III = SHT30 + QMP6988) の純粋ロジック。
//!
//! I2C・HTTP に触る側は `alc_hub_drivers::env`。ここは生バイトの換算、送信待ちの
//! 保持、送信本文の組み立て、返事の解釈だけを持つ (ホストでテストする)。
//!
//! # 時刻
//!
//! 端末は時計を持たない前提で、測定の時刻を**「何 ms 前か」(`age_ms`)** で送り、
//! サーバーが受信時刻から引いて実時刻にする。NTP が合う前の測定も失わない。

use std::collections::VecDeque;

use serde_json::{json, Value};

use crate::cfg::{DeviceConfig, WifiConfig};

/// SHT30 の I2C アドレス
pub const SHT30_ADDR: u8 = 0x44;
/// SHT30 の単発測定 (繰り返し精度 高・clock stretch なし)
pub const SHT30_MEASURE: [u8; 2] = [0x24, 0x00];
/// SHT30 のシリアル番号の読み出し (clock stretch なし)。Sensirion の資料「SHT3x Electronic Identification Code」。
/// データシートには無く、読めない個体があってもよい作りにする ([`SensorId::select`])
pub const SHT30_READ_SERIAL: [u8; 2] = [0x36, 0x82];
/// QMP6988 の I2C アドレス (ENV III は 0x70。0x56 は SDO を反転した個体)
pub const QMP6988_ADDRS: [u8; 2] = [0x70, 0x56];
/// QMP6988 のチップ ID (レジスタ [`QMP6988_REG_ID`])
pub const QMP6988_ID: u8 = 0x5C;
pub const QMP6988_REG_ID: u8 = 0xD1;
/// 補正係数の先頭 (25 バイト)
pub const QMP6988_REG_CALIB: u8 = 0xA0;
/// 測定値の先頭 (気圧 3 バイト + 温度 3 バイト)
pub const QMP6988_REG_DATA: u8 = 0xF7;
/// 起動時に順に書く (レジスタ, 値)。M5Unit-ENV の `QMP6988::begin` と同じ設定:
/// IIR 係数 4、温度 ×1・気圧 ×8、連続測定
pub const QMP6988_SETUP: [(u8, u8); 2] = [(0xF1, 0x02), (0xF4, 0x33)];
/// リセット (0xE6 を書き、待ってから 0x00 に戻す)
pub const QMP6988_REG_RESET: u8 = 0xE0;

/// SHT30 の応答 6 バイト → (温度 °C, 湿度 %RH)。CRC が合わなければ None
pub fn sht30_parse(raw: &[u8; 6]) -> Option<(f32, f32)> {
    if crc8(&raw[0..2]) != raw[2] || crc8(&raw[3..5]) != raw[5] {
        return None;
    }
    let t = f32::from(u16::from_be_bytes([raw[0], raw[1]]));
    let h = f32::from(u16::from_be_bytes([raw[3], raw[4]]));
    Some((-45.0 + 175.0 * t / 65535.0, 100.0 * h / 65535.0))
}

/// SHT30 のシリアル番号の応答 6 バイト → 番号。CRC が合わない・番号が入っていない (全 0 / 全 1) なら None
pub fn sht30_serial(raw: &[u8; 6]) -> Option<u32> {
    if crc8(&raw[0..2]) != raw[2] || crc8(&raw[3..5]) != raw[5] {
        return None;
    }
    let serial = u32::from_be_bytes([raw[0], raw[1], raw[3], raw[4]]);
    (serial != 0 && serial != u32::MAX).then_some(serial)
}

/// センサーの個体。校正の補正値は本体でなくこれに付く (ENV III を差し替えても、前の補正をかけない)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorId {
    /// SHT30 のシリアル番号
    Sht30(u32),
    /// 番号の読めない SHT30 の代わりに、同じ基板の QMP6988 の補正係数 (工場で 1 個ずつ書かれる) のハッシュ
    Qmp6988(u32),
}

impl SensorId {
    /// 今回読めたものから決める。`serial` を 1 回読み損ねただけで別の個体にしない
    pub fn select(prev: Option<Self>, serial: Option<u32>, qmp: Option<u32>) -> Option<Self> {
        match (serial, prev) {
            (Some(serial), _) => Some(Self::Sht30(serial)),
            (None, Some(Self::Sht30(_))) => prev,
            _ => qmp.map(Self::Qmp6988).or(prev),
        }
    }

    /// サーバーへ送る表記 (`sht30-0123abcd`)
    pub fn label(self) -> String {
        match self {
            Self::Sht30(n) => format!("sht30-{n:08x}"),
            Self::Qmp6988(n) => format!("qmp6988-{n:08x}"),
        }
    }
}

/// QMP6988 の補正係数の生バイト → 個体を見分ける値 (FNV-1a)
pub fn qmp6988_fingerprint(calib: &[u8; 25]) -> u32 {
    calib
        .iter()
        .fold(0x811C_9DC5, |h, b| (h ^ u32::from(*b)).wrapping_mul(0x0100_0193))
}

/// Sensirion の CRC-8 (多項式 0x31、初期値 0xFF)
fn crc8(data: &[u8]) -> u8 {
    data.iter().fold(0xFF, |crc, b| {
        (0..8).fold(crc ^ b, |c, _| {
            if c & 0x80 != 0 {
                (c << 1) ^ 0x31
            } else {
                c << 1
            }
        })
    })
}

/// QMP6988 の補正係数 (整数演算用に展開済み)。
/// 式と定数は M5Stack 公式 `M5Unit-ENV` の `src/QMP6988.cpp` (MIT) の移植
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Qmp6988Calib {
    a0: i64,
    a1: i64,
    a2: i64,
    b00: i64,
    bt1: i64,
    bt2: i64,
    bp1: i64,
    b11: i64,
    bp2: i64,
    b12: i64,
    b21: i64,
    bp3: i64,
}

impl Qmp6988Calib {
    pub fn parse(raw: &[u8; 25]) -> Self {
        let s16 = |i: usize| i64::from(i16::from_be_bytes([raw[i], raw[i + 1]]));
        // 20bit の符号付き (上位 16bit + 下位 4bit)
        let s20 = |i: usize, low: u8| {
            let v = (i32::from(raw[i]) << 12) | (i32::from(raw[i + 1]) << 4) | i32::from(low);
            i64::from((v << 12) >> 12)
        };
        Self {
            a0: s20(18, raw[24] & 0x0F),
            a1: 3608 * s16(20) - 1_731_677_965,
            a2: 16889 * s16(22) - 87_619_360,
            b00: s20(0, raw[24] >> 4),
            bt1: 2982 * s16(2) + 107_370_906,
            bt2: 329_854 * s16(4) + 108_083_093,
            bp1: 19923 * s16(6) + 1_133_836_764,
            b11: 2406 * s16(8) + 118_215_883,
            bp2: 3079 * s16(10) - 181_579_595,
            b12: 6846 * s16(12) + 85_590_281,
            b21: 13836 * s16(14) + 79_333_336,
            bp3: 2915 * s16(16) + 157_155_561,
        }
    }

    /// 測定値 6 バイト → 気圧 hPa。
    ///
    /// センサーの測定範囲 (300〜1100 hPa) を外れたら None — 測定が始まる前の
    /// 0 埋めや、抜けかけた配線の値を記録に入れない
    pub fn pressure_hpa(&self, raw: &[u8; 6]) -> Option<f32> {
        let s24 =
            |i: usize| i64::from(u32::from_be_bytes([0, raw[i], raw[i + 1], raw[i + 2]])) - 8_388_608;
        let hpa = self.pressure_q4(s24(0), self.temperature_q8(s24(3))) as f32 / 1600.0;
        (300.0..=1100.0).contains(&hpa).then_some(hpa)
    }

    /// 温度 (1/256 °C)。気圧の補正にだけ使う (室温は SHT30 の値を採る)
    fn temperature_q8(&self, dt: i64) -> i64 {
        let wk1 = self.a1 * dt;
        let wk2 = (((self.a2 * dt) >> 14) * dt) >> 10;
        let wk2 = ((wk1 + wk2) / 32767) >> 19;
        i64::from(((self.a0 + wk2) >> 4) as i16)
    }

    /// 気圧 (1/16 Pa)
    fn pressure_q4(&self, dp: i64, tx: i64) -> i64 {
        let mut wk1 = self.bt1 * tx + ((self.bp1 * dp) >> 5);
        let mut wk3 = (((self.bt2 * tx) >> 1) * tx) >> 8;
        wk3 += (((self.b11 * tx) >> 4) * dp) >> 1;
        wk3 += (((self.bp2 * dp) >> 13) * dp) >> 1;
        wk1 += wk3 >> 14;
        let mut wk3 = (((self.b12 * tx * tx) >> 22) * dp) >> 1;
        wk3 += ((((self.b21 * tx) >> 6) * dp) >> 23) * dp >> 1;
        wk3 += ((((self.bp3 * dp) >> 12) * dp) >> 23) * dp;
        wk1 += wk3 >> 15;
        ((wk1 / 32767) >> 11) + self.b00
    }
}

/// 1 回の測定。読めなかったセンサーの値は None (片方だけでも記録する)
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Reading {
    pub temperature_c: Option<f32>,
    pub humidity_pct: Option<f32>,
    pub pressure_hpa: Option<f32>,
    /// 温度と湿度を測った個体。分からなければ None
    pub sensor: Option<SensorId>,
}

impl Reading {
    /// どのセンサーも読めなかったか
    pub fn is_empty(&self) -> bool {
        self.temperature_c.is_none() && self.humidity_pct.is_none() && self.pressure_hpa.is_none()
    }

    /// `STATUS` 用の表記 (`T=23.45 H=45.67 P=1013.25`、無い値は `-`)
    pub fn label(&self) -> String {
        let f = |v: Option<f32>| v.map_or_else(|| "-".to_string(), |v| format!("{v:.2}"));
        format!(
            "T={} H={} P={}",
            f(self.temperature_c),
            f(self.humidity_pct),
            f(self.pressure_hpa)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Queued {
    seq: u32,
    /// 測った時点の稼働時間 [ms]
    at_ms: u64,
    reading: Reading,
}

/// 送信待ち。圏外の間ためておき、いっぱいなら**古いものから**捨てる。
/// 送れたことが分かるまで消さない (`(boot, seq)` でサーバーが重複を除く)
#[derive(Debug)]
pub struct Backlog {
    items: VecDeque<Queued>,
    capacity: usize,
    next_seq: u32,
}

impl Backlog {
    pub fn new(capacity: usize) -> Self {
        Self {
            items: VecDeque::new(),
            capacity,
            next_seq: 0,
        }
    }

    pub fn push(&mut self, at_ms: u64, reading: Reading) {
        if self.items.len() >= self.capacity {
            self.items.pop_front();
        }
        self.items.push_back(Queued {
            seq: self.next_seq,
            at_ms,
            reading,
        });
        self.next_seq = self.next_seq.wrapping_add(1);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 古い方から `max` 件までの送信本文と、入れた件数。`wifi_result` は試し終えた Wi-Fi の
    /// (番号, 使えたか)、`ota` は更新の進み具合。**0 件でも本文は作る** —
    /// 測れていなくても、版の報告と更新の受け取りは続けるため
    pub fn body(
        &self,
        max: usize,
        now_ms: u64,
        id: &Identity,
        wifi_result: Option<(u32, bool)>,
        ota: Option<&OtaState>,
    ) -> (String, usize) {
        let samples: Vec<Value> = self
            .items
            .iter()
            .take(max)
            .map(|q| {
                json!({
                    "seq": q.seq,
                    "age_ms": now_ms.saturating_sub(q.at_ms),
                    "temperature_c": q.reading.temperature_c.map(round2),
                    "humidity_pct": q.reading.humidity_pct.map(round2),
                    "pressure_hpa": q.reading.pressure_hpa.map(round2),
                    "sensor": q.reading.sensor.map(SensorId::label),
                })
            })
            .collect();
        let count = samples.len();
        let body = json!({
            "mac": id.mac,
            "boot": id.boot,
            "version": id.version,
            "slot": id.slot,
            "samples": samples,
            "wifi_result": wifi_result.map(|(rev, ok)| json!({ "rev": rev, "ok": ok })),
            "ota": ota.map(OtaState::json),
        });
        (body.to_string(), count)
    }

    /// 先頭の `count` 件が受理された
    pub fn ack(&mut self, count: usize) {
        self.items.drain(..count.min(self.items.len()));
    }
}

/// Wi-Fi での更新の進み具合。更新中は % を、だめだったら理由を送る
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtaState {
    Percent(u8),
    Failed(String),
}

impl OtaState {
    /// 理由の長さの上限 (文字)
    const REASON_MAX: usize = 120;

    /// `ota::ProgressSink` が受け取る JSON (`{"phase":…}`) から作る
    pub fn from_progress(payload: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(payload).ok()?;
        match v["phase"].as_str()? {
            "started" => Some(Self::Percent(0)),
            "download" => {
                let (got, total) = (v["received"].as_u64()?, v["total"].as_u64()?);
                // 100 は再起動の直前 (`ok`) だけ
                Some(Self::Percent((got * 100).checked_div(total)?.min(99) as u8))
            }
            "ok" => Some(Self::Percent(100)),
            "error" => Some(Self::Failed(
                v["message"].as_str()?.chars().take(Self::REASON_MAX).collect(),
            )),
            _ => None,
        }
    }

    fn json(&self) -> Value {
        match self {
            Self::Percent(p) => json!({ "percent": p }),
            Self::Failed(reason) => json!({ "error": reason }),
        }
    }
}

/// 送信本文に載せる端末の名乗り
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// 本体の MAC (小文字 hex 12 桁)。同じ鍵を 2 台に入れた間違いをサーバーが見つける
    pub mac: String,
    /// 起動ごとに変わる番号。`seq` は起動のたびに 0 へ戻るので、これと組で一意になる
    pub boot: u32,
    pub version: String,
    pub slot: String,
}

fn round2(v: f32) -> f64 {
    (f64::from(v) * 100.0).round() / 100.0
}

/// 次に試す Wi-Fi。`{"rev":3,"wifi":{"ssid":"…","password":"…"}}`
/// (形の検査は `CFG SET` と同じ [`DeviceConfig::from_json`])。送信の返事と、USB の
/// `ENV WIFI` のどちらから来ても同じ形
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiOffer {
    /// サーバーが振る番号。同じ番号は 2 度試さない
    pub rev: u32,
    pub wifi: WifiConfig,
}

impl WifiOffer {
    fn parse(json: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(json).ok()?;
        let rev = u32::try_from(v.get("rev")?.as_u64()?).ok()?;
        let wifi = DeviceConfig::from_json(json).ok()?.wifi?;
        Some(Self { rev, wifi })
    }
}

/// 送信への返事
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reply {
    /// 更新のイメージの URL
    pub ota_url: Option<String>,
    pub wifi: Option<WifiOffer>,
}

impl Reply {
    /// 読めない欄は無いものとして扱う。
    ///
    /// 更新の URL は**送り先 (`base`) の下だけ受ける** — 返事が書き換わっても、よその
    /// イメージを取りに行かない
    pub fn parse(reply: &str, base: &str) -> Self {
        let v: Value = serde_json::from_str(reply).unwrap_or_default();
        let ota_url = v["ota"]["url"]
            .as_str()
            .filter(|url| {
                url.strip_prefix(base.trim_end_matches('/'))
                    .is_some_and(|path| path.starts_with('/'))
            })
            .map(str::to_string);
        Self {
            ota_url,
            wifi: WifiOffer::parse(&v["wifi"].to_string()),
        }
    }
}

/// `ENV …` コマンド (送り先と端末の鍵の設定)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvCommand {
    /// 送り先 (`https://…`)
    Url(String),
    /// 端末の鍵 (小文字 hex 64 文字)。応答・ログに出さない
    Token(String),
    /// 次に試す Wi-Fi。結果は `EVT ENV_WIFI rev=<番号> ok=<0|1>`
    Wifi(WifiOffer),
}

impl EnvCommand {
    /// `ENV` に続く部分を解釈する。エラーは値を含めない (鍵やパスワードを写さない)
    pub fn parse(args: &str) -> Result<Self, String> {
        let (sub, value) = args.trim().split_once(char::is_whitespace).unwrap_or_default();
        let value = value.trim();
        let command = match sub.to_ascii_uppercase().as_str() {
            "URL" => (value.starts_with("https://")
                && value.len() < 160
                && !value.contains(char::is_whitespace))
            .then(|| Self::Url(value.trim_end_matches('/').to_string())),
            "TOKEN" => valid_token(value).then(|| Self::Token(value.to_string())),
            "WIFI" => WifiOffer::parse(value).map(Self::Wifi),
            _ => None,
        };
        command.ok_or_else(|| {
            "ERR ENV: URL <https://…> か TOKEN <小文字 hex 64 文字> か WIFI <json> が必要です".into()
        })
    }
}

/// 端末の鍵の形か
pub fn valid_token(t: &str) -> bool {
    t.len() == 64 && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sht30_converts_and_checks_crc() {
        // データシートの CRC 例: 0xBEEF → 0x92
        assert_eq!(crc8(&[0xBE, 0xEF]), 0x92);
        let raw = [0xBE, 0xEF, 0x92, 0xBE, 0xEF, 0x92];
        let (t, h) = sht30_parse(&raw).unwrap();
        assert!((t - 85.523).abs() < 0.01, "{t}");
        assert!((h - 74.584).abs() < 0.01, "{h}");
        assert_eq!(sht30_parse(&[0xBE, 0xEF, 0x93, 0xBE, 0xEF, 0x92]), None);
        assert_eq!(sht30_parse(&[0xBE, 0xEF, 0x92, 0xBE, 0xEF, 0x93]), None);
    }

    #[test]
    fn sensor_id_prefers_serial_and_survives_a_missed_read() {
        assert_eq!(sht30_serial(&[0xBE, 0xEF, 0x92, 0xBE, 0xEF, 0x92]), Some(0xBEEF_BEEF));
        assert_eq!(sht30_serial(&[0xBE, 0xEF, 0x93, 0xBE, 0xEF, 0x92]), None);
        assert_eq!(sht30_serial(&[0xBE, 0xEF, 0x92, 0xBE, 0xEF, 0x93]), None);
        let blank = |b: u8| [b, b, crc8(&[b, b]), b, b, crc8(&[b, b])];
        assert_eq!(sht30_serial(&blank(0)), None);
        assert_eq!(sht30_serial(&blank(0xFF)), None);

        let (sht, qmp) = (SensorId::Sht30(0xAB), SensorId::Qmp6988(2));
        assert_eq!(SensorId::select(Some(qmp), Some(0xAB), Some(2)), Some(sht));
        assert_eq!(SensorId::select(Some(sht), None, Some(2)), Some(sht));
        assert_eq!(SensorId::select(None, None, Some(2)), Some(qmp));
        assert_eq!(SensorId::select(Some(qmp), None, None), Some(qmp));
        // 番号の無い個体どうしの差し替え
        assert_eq!(SensorId::select(Some(qmp), None, Some(3)), Some(SensorId::Qmp6988(3)));
        assert_eq!(SensorId::select(None, None, None), None);
        assert_eq!(sht.label(), "sht30-000000ab");
        assert_eq!(qmp.label(), "qmp6988-00000002");
        assert_ne!(qmp6988_fingerprint(&REF_CALIB), qmp6988_fingerprint(&[0; 25]));
    }

    /// 係数 0 のときは定数項だけが残る。負の 20bit 係数の符号拡張もここで見る
    #[test]
    fn qmp6988_calibration_layout() {
        let mut raw = [0u8; 25];
        raw[18] = 0xFF;
        raw[19] = 0xFF;
        raw[24] = 0x2E; // b00 の下位 = 2、a0 の下位 = 0xE
        raw[0] = 0x01;
        raw[20] = 0xFF;
        raw[21] = 0xFF; // a1 = -1
        let c = Qmp6988Calib::parse(&raw);
        assert_eq!(c.a0, -2);
        assert_eq!(c.b00, 0x1002);
        assert_eq!(c.a1, -3608 - 1_731_677_965);
        assert_eq!(c.bp3, 157_155_561);
    }

    /// 期待値は M5 公式の C++ をホストで動かした出力 (下の係数と生値)
    #[test]
    fn qmp6988_matches_reference() {
        let c = Qmp6988Calib::parse(&REF_CALIB);
        for (raw, t_q8, p_q4) in REF_CASES {
            let s24 = |i: usize| {
                i64::from(u32::from_be_bytes([0, raw[i], raw[i + 1], raw[i + 2]])) - 8_388_608
            };
            let t = c.temperature_q8(s24(3));
            assert_eq!((t, c.pressure_q4(s24(0), t)), (t_q8, p_q4));
        }
    }

    #[test]
    fn qmp6988_rejects_out_of_range() {
        let c = Qmp6988Calib::parse(&REF_CALIB);
        assert!(c.pressure_hpa(&REF_CASES[0].0).is_some());
        assert_eq!(c.pressure_hpa(&[0; 6]), None);
    }

    fn reading(t: f32) -> Reading {
        Reading {
            temperature_c: Some(t),
            sensor: Some(SensorId::Sht30(0xAB)),
            ..Reading::default()
        }
    }

    fn id() -> Identity {
        Identity {
            mac: "0123456789ab".into(),
            boot: 7,
            version: "0.1.0+abc".into(),
            slot: "ota_0".into(),
        }
    }

    #[test]
    fn reading_label_and_empty() {
        assert!(Reading::default().is_empty());
        assert!(!reading(1.0).is_empty());
        assert_eq!(reading(23.456).label(), "T=23.46 H=- P=-");
    }

    #[test]
    fn backlog_drops_oldest_and_keeps_until_ack() {
        let mut b = Backlog::new(2);
        assert!(b.is_empty());
        for i in 0..3u8 {
            b.push(u64::from(i) * 1000, reading(f32::from(i) + 0.126));
        }
        assert_eq!(b.len(), 2);
        let (body, n) = b.body(1, 5000, &id(), Some((3, true)), Some(&OtaState::Percent(42)));
        assert_eq!(n, 1);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["mac"], "0123456789ab");
        assert_eq!(v["boot"], 7);
        assert_eq!(v["version"], "0.1.0+abc");
        assert_eq!(v["slot"], "ota_0");
        assert_eq!(v["wifi_result"], json!({ "rev": 3, "ok": true }));
        assert_eq!(v["ota"], json!({ "percent": 42 }));
        // 0 番は捨てられ、1 番が先頭
        assert_eq!(v["samples"][0]["seq"], 1);
        assert_eq!(v["samples"][0]["age_ms"], 4000);
        assert_eq!(v["samples"][0]["temperature_c"], 1.13);
        assert_eq!(v["samples"][0]["pressure_hpa"], Value::Null);
        assert_eq!(v["samples"][0]["sensor"], "sht30-000000ab");
        b.ack(1);
        assert_eq!(b.len(), 1);
        b.ack(9); // 多すぎても落ちない
        let (body, n) = b.body(10, 0, &id(), None, None);
        assert_eq!(n, 0);
        assert!(body.contains(r#""samples":[]"#) && body.contains(r#""wifi_result":null"#));
    }

    #[test]
    fn ota_state_from_progress() {
        let p = |s: &str| OtaState::from_progress(s);
        assert_eq!(p(r#"{"phase":"started","message":"x"}"#), Some(OtaState::Percent(0)));
        assert_eq!(
            p(r#"{"phase":"download","received":50,"total":200}"#),
            Some(OtaState::Percent(25))
        );
        assert_eq!(
            p(r#"{"phase":"download","received":200,"total":200}"#),
            Some(OtaState::Percent(99))
        );
        assert_eq!(p(r#"{"phase":"ok","bytes":1}"#), Some(OtaState::Percent(100)));
        let long = p(&format!(r#"{{"phase":"error","message":"{}"}}"#, "あ".repeat(200)));
        assert_eq!(long, Some(OtaState::Failed("あ".repeat(120))));
        assert_eq!(long.unwrap().json()["error"].as_str().unwrap().chars().count(), 120);
        // 大きさが分からない (total 0)・知らない段・壊れた行は何も言わない
        for none in [
            r#"{"phase":"download","received":1,"total":0}"#,
            r#"{"phase":"x"}"#,
            "{}",
            "x",
        ] {
            assert_eq!(p(none), None, "{none}");
        }
    }

    #[test]
    fn reply_takes_ota_only_under_base() {
        let base = "https://env.example.com/";
        let ok = r#"{"ota":{"url":"https://env.example.com/v1/firmware/a.bin"},"wifi":null}"#;
        assert_eq!(
            Reply::parse(ok, base),
            Reply {
                ota_url: Some("https://env.example.com/v1/firmware/a.bin".into()),
                wifi: None
            }
        );
        for bad in [
            "",
            "{}",
            r#"{"ota":null}"#,
            r#"{"ota":{"url":1}}"#,
            r#"{"ota":{"url":"https://evil.example.com/a.bin"}}"#,
            r#"{"ota":{"url":"https://env.example.com.evil.example/a.bin"}}"#,
        ] {
            assert_eq!(Reply::parse(bad, base), Reply::default(), "{bad}");
        }
    }

    #[test]
    fn wifi_offer_is_same_from_reply_and_usb() {
        let offer = r#"{"rev":3,"wifi":{"ssid":"my  AP","password":"a b"}}"#;
        let want = WifiOffer {
            rev: 3,
            wifi: WifiConfig {
                ssid: "my  AP".into(),
                password: "a b".into(),
            },
        };
        let reply = Reply::parse(&format!(r#"{{"wifi":{offer}}}"#), "https://x");
        assert_eq!(reply.wifi, Some(want.clone()));
        assert_eq!(
            EnvCommand::parse(&format!("WIFI {offer}")),
            Ok(EnvCommand::Wifi(want))
        );
        for bad in [
            "x",
            "{}",
            r#"{"rev":"3"}"#,
            r#"{"rev":4294967296}"#,
            r#"{"rev":3}"#,
            r#"{"rev":3,"wifi":{"ssid":""}}"#,
        ] {
            assert_eq!(WifiOffer::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn command_parses_and_never_echoes() {
        assert_eq!(
            EnvCommand::parse("url https://env.example.com/"),
            Ok(EnvCommand::Url("https://env.example.com".into()))
        );
        let token = "0a".repeat(32);
        assert_eq!(
            EnvCommand::parse(&format!("TOKEN {token}")),
            Ok(EnvCommand::Token(token.clone()))
        );
        for bad in [
            String::new(),
            "URL http://x".into(),
            "URL https://x y".into(),
            "TOKEN 12SECRET".into(),
            format!("TOKEN {token} x"),
            "WIFI SECRET".into(),
            "NOPE x".into(),
        ] {
            let e = EnvCommand::parse(&bad).unwrap_err();
            assert!(e.starts_with("ERR ENV:") && !e.contains("SECRET"));
        }
    }

    const REF_CALIB: [u8; 25] = [
        0xEE, 0x3A, 0xF9, 0x10, 0x05, 0x20, 0xE6, 0x7C, 0x01, 0xD4, 0xF5, 0x62, 0x09,
        0xB0, 0xF9, 0x4E, 0x03, 0x15, 0xFA, 0xC1, 0x0C, 0x33, 0xFD, 0x08, 0x5B,
    ];
    /// (生値 6 バイト, 温度 1/256 °C, 気圧 1/16 Pa)
    const REF_CASES: [([u8; 6], i64, i64); 6] = [
        ([0x9A, 0xBC, 0xDE, 0x7A, 0x50, 0x00], 987, 732_648),
        ([0x9A, 0xBC, 0xDE, 0x6A, 0x12, 0x34], 7_607, 783_153),
        ([0x9A, 0xBC, 0xDE, 0x86, 0x00, 0x00], -3_807, 696_659),
        ([0x5B, 0x12, 0x34, 0x70, 0x00, 0x00], 5_196, -1_330_031),
        ([0x70, 0x00, 0x00, 0x86, 0x00, 0x00], -3_807, -569_345),
        ([0x30, 0x00, 0x01, 0x7F, 0x00, 0x00], -933, -3_102_757),
    ];
}
