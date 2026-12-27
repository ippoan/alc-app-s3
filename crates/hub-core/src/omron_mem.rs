//! オムロン血圧計の設定メモリーの読み書き (日時の設定) の電文。純粋ロジック。
//!
//! チューブレスの機種 (広告名の機種コード `0000001F`) は電池が切れると日時を失い、本体の
//! ボタンでは合わせられない (「通信をおこなって日時を設定してください」)。標準の Current Time
//! (0x2A2B) への書き込みは 0x80 で断られ、設定メモリーへ直接書くと通る (2026-12-27 に実機で確認)。
//! 電文と番地は omblepy (<https://github.com/userx14/omblepy>) の `hem-7600t` と同じ。
//!
//! 電文 = `長さ, 種別 2, 番地 2 (BE), データ長, データ, 0, XOR`。全バイトの XOR が 0 になる。
//! 16 バイトを超える分は次の特性 (TX[1] / RX[1]) に分かれる。

use crate::clock::{civil_from_days, MIN_SYNCED_SECS};

/// 日時のブロックの長さ
pub const TIME_BLOCK_LEN: usize = 10;
/// 日時のブロックを読む番地
const TIME_READ_ADDR: u16 = 0x0274;
/// 日時のブロックを書く番地 (読む番地とは別)
const TIME_WRITE_ADDR: u16 = 0x029a;

/// 応答の種別: 開始
pub const ACK_START: [u8; 2] = [0x80, 0x00];
/// 応答の種別: 読み出し
pub const ACK_READ: [u8; 2] = [0x81, 0x00];
/// 応答の種別: 書き込み
pub const ACK_WRITE: [u8; 2] = [0x81, 0xc0];
/// 応答の種別: 終了
pub const ACK_END: [u8; 2] = [0x8f, 0x00];

fn frame(kind: [u8; 2], addr: u16, len: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![data.len() as u8 + 8, kind[0], kind[1]];
    f.extend_from_slice(&addr.to_be_bytes());
    f.push(len);
    f.extend_from_slice(data);
    f.push(0);
    f.push(f.iter().fold(0, |x, b| x ^ b));
    f
}

/// 読み書きの開始
pub fn start_frame() -> Vec<u8> {
    frame([0x00, 0x00], 0, 0x10, &[])
}

/// 日時のブロックの読み出し
pub fn read_time_frame() -> Vec<u8> {
    frame([0x01, 0x00], TIME_READ_ADDR, TIME_BLOCK_LEN as u8, &[])
}

/// 日時のブロックの書き込み
pub fn write_time_frame(block: &[u8; TIME_BLOCK_LEN]) -> Vec<u8> {
    frame([0x01, 0xc0], TIME_WRITE_ADDR, TIME_BLOCK_LEN as u8, block)
}

/// 読み書きの終了 (書いた内容はこのあと反映される)
pub fn end_frame() -> Vec<u8> {
    frame([0x0f, 0x00], 0, 0, &[])
}

/// 機器の応答
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub kind: [u8; 2],
    pub data: Vec<u8>,
}

/// RX[0] と RX[1] に届いた分を 1 つの応答に組む。まだ揃っていない・壊れているなら `None`。
/// データ長より短い応答 (終了の応答は状態をデータ長の位置に入れる) は、データを空にする
pub fn parse_reply(ch0: &[u8], ch1: &[u8]) -> Option<Reply> {
    let len = usize::from(*ch0.first()?);
    let mut all = ch0.to_vec();
    if len > 16 {
        all.extend_from_slice(ch1);
    }
    let f = all.get(..len).filter(|f| f.len() >= 8)?;
    if f.iter().fold(0, |x, b| x ^ b) != 0 {
        return None;
    }
    let data = f[6..len - 2].get(..usize::from(f[5])).unwrap_or(&[]);
    Some(Reply {
        kind: [f[1], f[2]],
        data: data.to_vec(),
    })
}

/// 今のブロックと Unix 秒 (UTC) から、日本時間の日時を入れた新しいブロックを作る。
/// ブロックは `そのまま残す 2, 月, 年-2000, 時, 日, 秒, 分, 0, 先頭 8 バイトの和`。
/// **今のブロックの和が合わなければ `None`** — 番地の割り当てが違う機種なので書いてはいけない。
/// 全部 0 も和が合ってしまうので断る。時計が未同期のときも `None`
pub fn time_block(current: &[u8], unix_secs: i64) -> Option<[u8; TIME_BLOCK_LEN]> {
    let cur: &[u8; TIME_BLOCK_LEN] = current.try_into().ok()?;
    if cur.iter().all(|b| *b == 0) || sum8(&cur[..8]) != cur[9] || unix_secs < MIN_SYNCED_SECS {
        return None;
    }
    let t = unix_secs + 9 * 3600; // JST = UTC+9
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let sod = t.rem_euclid(86_400);
    let mut b = [
        cur[0],
        cur[1],
        m as u8,
        (y - 2000) as u8,
        (sod / 3600) as u8,
        d as u8,
        (sod % 60) as u8,
        (sod % 3600 / 60) as u8,
        0,
        0,
    ];
    b[9] = sum8(&b[..8]);
    Some(b)
}

fn sum8(b: &[u8]) -> u8 {
    b.iter().fold(0, |s, x| s.wrapping_add(*x))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 実機 (2026-12-27) から読んだブロック
    const CUR: [u8; 10] = [0xa0, 0xc0, 0x07, 0x1a, 0x0d, 0x0c, 0x3f, 0x36, 0xf0, 0x0f];
    /// 2026-12-27 11:04:12 JST
    const T: i64 = 1_798_337_052;

    #[test]
    fn frames_match_the_real_device() {
        assert_eq!(start_frame(), [8, 0, 0, 0, 0, 0x10, 0, 0x18]);
        assert_eq!(end_frame(), [8, 0x0f, 0, 0, 0, 0, 0, 7]);
        assert_eq!(read_time_frame()[..6], [8, 1, 0, 0x02, 0x74, 10]);
        let w = write_time_frame(&CUR);
        assert_eq!(w.len(), 18);
        assert_eq!(w[..6], [18, 1, 0xc0, 0x02, 0x9a, 10]);
        assert_eq!(w.iter().fold(0, |x, b| x ^ b), 0);
    }

    #[test]
    fn time_block_matches_what_the_device_accepted() {
        assert_eq!(
            time_block(&CUR, T),
            Some([0xa0, 0xc0, 0x0c, 0x1a, 0x0b, 0x1b, 0x0c, 0x04, 0x00, 0xbc])
        );
    }

    #[test]
    fn time_block_refuses_unknown_layout_and_unsynced_clock() {
        assert_eq!(time_block(&CUR[..9], T), None);
        assert_eq!(time_block(&[0; 10], T), None);
        assert_eq!(time_block(&[0xff; 10], T), None);
        assert_eq!(time_block(&CUR, 60), None);
    }

    #[test]
    fn reply_is_joined_from_two_channels() {
        // 書き込みの応答 (実機)
        let ch0 = [
            0x12, 0x81, 0xc0, 0x02, 0x9a, 0x0a, 0xa0, 0xc0, 0x0c, 0x1a, 0x0b, 0x1b, 0x0c, 0x04,
            0x00, 0xbc,
        ];
        let r = parse_reply(&ch0, &[0x00, 0x13]).unwrap();
        assert_eq!(r.kind, ACK_WRITE);
        assert_eq!(r.data, ch0[6..]);
        // 片方だけ・空・壊れたもの
        assert_eq!(parse_reply(&ch0, &[]), None);
        assert_eq!(parse_reply(&[], &[]), None);
        assert_eq!(parse_reply(&ch0, &[0x00, 0x14]), None);
        // 終了の応答は 1 本で届く
        let r = parse_reply(&[8, 0x8f, 0, 0, 0, 0, 0, 0x87], &[]).unwrap();
        assert_eq!((r.kind, r.data), (ACK_END, vec![]));
        // 終了でエラーの状態 5 が入った応答
        let r = parse_reply(&[8, 0x8f, 0, 0, 0, 5, 0, 0x82], &[]).unwrap();
        assert_eq!((r.kind, r.data), (ACK_END, vec![]));
    }
}
