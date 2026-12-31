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

/// SHT30 の I2C アドレス
pub const SHT30_ADDR: u8 = 0x44;
/// SHT30 の単発測定 (繰り返し精度 高・clock stretch なし)
pub const SHT30_MEASURE: [u8; 2] = [0x24, 0x00];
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

    /// 古い方から `max` 件までの送信本文と、入れた件数。**0 件でも本文は作る** —
    /// 測れていなくても、版の報告と更新の受け取りは続けるため
    pub fn body(&self, max: usize, now_ms: u64, id: &Identity) -> (String, usize) {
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
        });
        (body.to_string(), count)
    }

    /// 先頭の `count` 件が受理された
    pub fn ack(&mut self, count: usize) {
        self.items.drain(..count.min(self.items.len()));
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

/// 送信への返事から更新の指示 (イメージの URL) を取り出す。
///
/// **送り先 (`base`) の下の URL だけ受ける** — 返事が書き換わっても、よそのイメージを
/// 取りに行かない。形が違う・指示が無いときは None
pub fn ota_url(reply: &str, base: &str) -> Option<String> {
    let v: Value = serde_json::from_str(reply).ok()?;
    let url = v.get("ota")?.get("url")?.as_str()?;
    url.strip_prefix(base.trim_end_matches('/'))?
        .starts_with('/')
        .then(|| url.to_string())
}

/// `ENV …` コマンド (送り先と端末の鍵の設定)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvCommand {
    /// 送り先 (`https://…`)
    Url(String),
    /// 端末の鍵 (小文字 hex 64 文字)。応答・ログに出さない
    Token(String),
}

impl EnvCommand {
    /// `ENV` に続く部分を解釈する。エラーは値を含めない (鍵の打ち間違いを写さない)
    pub fn parse<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<Self, String> {
        let sub = args.next().unwrap_or("").to_ascii_uppercase();
        match (sub.as_str(), args.next(), args.next()) {
            ("URL", Some(url), None) if url.starts_with("https://") && url.len() < 160 => {
                Ok(Self::Url(url.trim_end_matches('/').to_string()))
            }
            ("TOKEN", Some(t), None) if valid_token(t) => Ok(Self::Token(t.to_string())),
            _ => Err("ERR ENV: URL <https://…> か TOKEN <小文字 hex 64 文字> が必要です".into()),
        }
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
        let (body, n) = b.body(1, 5000, &id());
        assert_eq!(n, 1);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["mac"], "0123456789ab");
        assert_eq!(v["boot"], 7);
        assert_eq!(v["version"], "0.1.0+abc");
        assert_eq!(v["slot"], "ota_0");
        // 0 番は捨てられ、1 番が先頭
        assert_eq!(v["samples"][0]["seq"], 1);
        assert_eq!(v["samples"][0]["age_ms"], 4000);
        assert_eq!(v["samples"][0]["temperature_c"], 1.13);
        assert_eq!(v["samples"][0]["pressure_hpa"], Value::Null);
        b.ack(1);
        assert_eq!(b.len(), 1);
        b.ack(9); // 多すぎても落ちない
        let (body, n) = b.body(10, 0, &id());
        assert_eq!(n, 0);
        assert!(body.contains(r#""samples":[]"#));
    }

    #[test]
    fn ota_url_only_under_base() {
        let base = "https://env.example.com/";
        let ok = r#"{"ota":{"url":"https://env.example.com/v1/firmware/a.bin"}}"#;
        assert_eq!(
            ota_url(ok, base).as_deref(),
            Some("https://env.example.com/v1/firmware/a.bin")
        );
        for bad in [
            "",
            "{}",
            r#"{"ota":null}"#,
            r#"{"ota":{"url":1}}"#,
            r#"{"ota":{"url":"https://evil.example.com/a.bin"}}"#,
            r#"{"ota":{"url":"https://env.example.com.evil.example/a.bin"}}"#,
        ] {
            assert_eq!(ota_url(bad, base), None, "{bad}");
        }
    }

    #[test]
    fn command_parses_and_never_echoes() {
        let parse = |s: &str| EnvCommand::parse(s.split_whitespace());
        assert_eq!(
            parse("url https://env.example.com/"),
            Ok(EnvCommand::Url("https://env.example.com".into()))
        );
        let token = "0a".repeat(32);
        assert_eq!(
            parse(&format!("TOKEN {token}")),
            Ok(EnvCommand::Token(token.clone()))
        );
        for bad in [
            String::new(),
            "URL http://x".into(),
            "TOKEN 12SECRET".into(),
            format!("TOKEN {token} x"),
            format!("TOKEN {}", "G".repeat(64)),
        ] {
            let e = parse(&bad).unwrap_err();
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
