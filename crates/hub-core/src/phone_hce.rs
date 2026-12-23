//! 携帯 (Android の HCE) に問いを送り、署名つきの答えを受け取る往復の純粋部分
//! (ippoan/alc-app#1250)。
//!
//! 画面が `HCE VALUE <値> <残り秒>` で渡した値を、端末が NFC で携帯へ 2 往復で渡す:
//!
//! 1. [`SELECT`] → `90 00`
//! 2. [`challenge`] (値 8B + 乱数 4B) → `<状態 1B> <署名 12B> 90 00`
//!
//! 答えは [`evt_line`] の 1 行で画面へ渡し、署名の検算はサーバーがする。端末は鍵を持たない。
//! **値・乱数・署名はログ・リング・応答に出さない** (出口は `EVT PHONE` の行だけ)。

use std::fmt;

/// 携帯のアプリを選ぶ SELECT。AID は `F0 "ALCHCE" 02`
pub const SELECT: [u8; 14] = [
    0x00, 0xA4, 0x04, 0x00, 0x08, 0xF0, 0x41, 0x4C, 0x43, 0x48, 0x43, 0x45, 0x02, 0x00,
];

/// 残り秒の上限
pub const VALUE_SECS_MAX: u16 = 300;

/// 応答がこれだけ途切れたら次の 1 回 (置き直し) とみなす (ms)
pub const GAP_MS: u64 = 1_000;

const SW_OK: [u8; 2] = [0x90, 0x00];

/// サーバーが配る値。`Debug` でも中身を出さない (`HostCommand` は丸ごとログに出ることがある)
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Value([u8; 8]);

impl Value {
    /// 小文字の 16 進ちょうど 16 桁だけを受ける
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        u64::from_str_radix(s, 16).ok().map(|v| Self(v.to_be_bytes()))
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Value(..)")
    }
}

/// 残り秒 (`1`〜`300`、数字だけ) を読む
pub fn parse_secs(s: &str) -> Option<u16> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|n| (1..=VALUE_SECS_MAX).contains(n))
}

/// 値を期限まで RAM に持つ入れ物。時刻は端末の単調な時計 (起動からの ms)
#[derive(Default)]
pub struct Slot(Option<(Value, u64)>);

impl Slot {
    pub const fn new() -> Self {
        Self(None)
    }

    /// 値を入れる (前の値は捨てる)
    pub fn set(&mut self, value: Value, secs: u16, now_ms: u64) {
        self.0 = Some((value, now_ms + u64::from(secs) * 1000));
    }

    /// 期限内の値。過ぎていれば消して `None`
    pub fn get(&mut self, now_ms: u64) -> Option<Value> {
        self.0 = self.0.filter(|(_, until)| now_ms < *until);
        self.0.map(|(value, _)| value)
    }
}

/// **1 回置くごとに 1 回だけ**打つための判定。失敗しても打ち直さない
/// (打ち直すと FeliCa の IDm が先に画面へ届く)
#[derive(Default)]
pub struct Tap {
    /// 携帯らしい応答が最後にあった時刻
    last_ms: Option<u64>,
    /// この周に携帯らしい応答があったか
    seen: bool,
    /// この 1 回でもう打ったか
    tried: bool,
}

impl Tap {
    /// 周の先頭と、乱数でない UID (= 普通のカード) が読めたときに呼ぶ
    pub fn clear_cycle(&mut self) {
        self.seen = false;
    }

    /// 携帯らしい応答 (B が -8 / F が読めた / A が乱数 UID) があった
    pub fn seen(&mut self, now_ms: u64) {
        if self.last_ms.map_or(true, |t| now_ms.saturating_sub(t) >= GAP_MS) {
            self.tried = false;
        }
        self.last_ms = Some(now_ms);
        self.seen = true;
    }

    /// この周に打つか
    pub fn due(&self) -> bool {
        self.seen && !self.tried
    }

    /// 打ち終えた。往復に掛かった時間は「途切れ」に数えない
    pub fn done(&mut self, now_ms: u64) {
        self.tried = true;
        self.last_ms = Some(now_ms);
    }
}

/// 2 つ目の APDU: `80 10 00 00 0C <値 8B> <乱数 4B> 00`
pub fn challenge(value: Value, nonce: [u8; 4]) -> [u8; 18] {
    let mut cmd = [0u8; 18];
    cmd[..5].copy_from_slice(&[0x80, 0x10, 0x00, 0x00, 0x0C]);
    cmd[5..13].copy_from_slice(&value.0);
    cmd[13..17].copy_from_slice(&nonce);
    cmd
}

/// [`SELECT`] の応答が `90 00` か
pub fn selected(rsp: &[u8]) -> bool {
    rsp == SW_OK
}

/// [`challenge`] の応答から画面へ渡す行を作る。
/// `<状態 1B> <署名 12B> 90 00` 以外 (登録が無いときの `69 85` を含む) は `None`
pub fn evt_line(value: Value, nonce: [u8; 4], rsp: &[u8]) -> Option<String> {
    let answer = rsp.strip_suffix(&SW_OK).filter(|a| a.len() == 13)?;
    let (status, sig) = answer.split_at(1);
    let hex: String = [&value.0[..], status, &nonce, sig]
        .concat()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(format!("EVT PHONE {hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: &str = "0123456789abcdef";

    fn value() -> Value {
        Value::parse(V).unwrap()
    }

    #[test]
    fn value_is_exactly_16_lowercase_hex() {
        assert_eq!(value().0, [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        for bad in ["", "0123456789abcde", "0123456789abcdef0", "0123456789ABCDEF", "0123456789abcdeg", "+123456789abcdef"] {
            assert_eq!(Value::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn value_debug_hides_the_bytes() {
        assert_eq!(format!("{:?}", value()), "Value(..)");
    }

    #[test]
    fn secs_range() {
        assert_eq!(parse_secs("1"), Some(1));
        assert_eq!(parse_secs("300"), Some(300));
        for bad in ["", "0", "301", "99999", "-1", "+5", "1.5", "a"] {
            assert_eq!(parse_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn slot_keeps_the_value_until_the_deadline() {
        let mut slot = Slot::new();
        assert_eq!(slot.get(0), None);
        slot.set(value(), 2, 1_000);
        assert_eq!(slot.get(1_000), Some(value()));
        assert_eq!(slot.get(2_999), Some(value()));
        assert_eq!(slot.get(3_000), None);
        // 過ぎたら消えている (時計が戻っても生き返らない)
        assert_eq!(slot.get(1_000), None);
    }

    #[test]
    fn slot_replaces_value_and_deadline() {
        let mut slot = Slot::default();
        slot.set(value(), 300, 0);
        let next = Value::parse("ffffffffffffffff").unwrap();
        slot.set(next, 1, 0);
        assert_eq!(slot.get(999), Some(next));
        assert_eq!(slot.get(1_000), None);
    }

    #[test]
    fn tap_fires_once_per_placement() {
        let mut tap = Tap::default();
        assert!(!tap.due());
        tap.seen(100);
        assert!(tap.due());
        tap.done(900);
        assert!(!tap.due());
        // 載せたまま: 次の周も打たない (間隔は打ち終わりから数える)
        for now in [1_800, 2_700, 3_600] {
            tap.clear_cycle();
            tap.seen(now);
            assert!(!tap.due());
        }
        // 1 秒途切れたら次の 1 回
        tap.clear_cycle();
        tap.seen(3_600 + GAP_MS);
        assert!(tap.due());
    }

    #[test]
    fn tap_is_not_due_without_a_phone_this_cycle() {
        let mut tap = Tap::default();
        tap.seen(100);
        // 普通のカードだった / 次の周で応答が無い
        tap.clear_cycle();
        assert!(!tap.due());
        // 打っていないので、続けて見えた周には打てる
        tap.seen(200);
        assert!(tap.due());
    }

    #[test]
    fn apdus() {
        assert_eq!(&SELECT[5..13], b"\xF0ALCHCE\x02");
        assert_eq!(
            challenge(value(), [0xde, 0xad, 0xbe, 0xef]),
            [
                0x80, 0x10, 0x00, 0x00, 0x0C, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xde,
                0xad, 0xbe, 0xef, 0x00
            ]
        );
        assert!(selected(&[0x90, 0x00]));
        for bad in [&[][..], &[0x6A, 0x82], &[0x01, 0x90, 0x00]] {
            assert!(!selected(bad));
        }
    }

    #[test]
    fn evt_line_is_50_hex_digits_in_contract_order() {
        let mut rsp = vec![0x03];
        rsp.extend(0x10..0x1c);
        rsp.extend(SW_OK);
        let line = evt_line(value(), [0xde, 0xad, 0xbe, 0xef], &rsp).unwrap();
        assert_eq!(
            line,
            "EVT PHONE 0123456789abcdef03deadbeef101112131415161718191a1b"
        );
        assert_eq!(line.len(), "EVT PHONE ".len() + 50);
    }

    #[test]
    fn evt_line_rejects_anything_else() {
        let ok_len = [0u8; 13];
        let bad_sw = [&ok_len[..], &[0x69, 0x85]].concat();
        let short = [&ok_len[1..], &SW_OK].concat();
        let long = [&ok_len[..], &[0x00], &SW_OK].concat();
        for bad in [&[][..], &[0x69, 0x85], &[0x90, 0x00], &bad_sw, &short, &long] {
            assert_eq!(evt_line(value(), [0; 4], bad), None);
        }
    }
}
