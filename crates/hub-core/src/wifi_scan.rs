//! 周りの Wi-Fi の一覧 (`WIFI SCAN` と Improv の一覧の共通部)。

use serde_json::json;

/// 見つかった AP 1 つ: (SSID, RSSI, 認証あり)
pub type ScanEntry = (String, i8, bool);

/// `WIFI SCAN` で返す上限。1 行で返すので、都市部の数十件を全部は載せない
const LINE_MAX: usize = 20;

/// 電波の強い順に並べ、名前の無いもの (ステルス) と同じ名前の 2 つ目以降を除く
pub fn tidy(mut aps: Vec<ScanEntry>) -> Vec<ScanEntry> {
    aps.sort_by_key(|ap| core::cmp::Reverse(ap.1));
    let mut seen = std::collections::HashSet::new();
    aps.retain(|(ssid, _, _)| !ssid.is_empty() && seen.insert(ssid.clone()));
    aps
}

/// `WIFI SCAN` の応答 (`WIFI SCAN [{"ssid":"…","rssi":-50,"auth":true},…]`、強い順)
pub fn line(aps: &[ScanEntry]) -> String {
    let list: Vec<_> = aps
        .iter()
        .take(LINE_MAX)
        .map(|(ssid, rssi, auth)| json!({ "ssid": ssid, "rssi": rssi, "auth": auth }))
        .collect();
    format!("WIFI SCAN {}", json!(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ap(ssid: &str, rssi: i8) -> ScanEntry {
        (ssid.into(), rssi, true)
    }

    #[test]
    fn tidy_sorts_and_drops_hidden_and_duplicates() {
        let got = tidy(vec![ap("b", -80), ap("", -20), ap("a", -60), ap("b", -40)]);
        assert_eq!(got, vec![ap("b", -40), ap("a", -60)]);
    }

    #[test]
    fn line_is_one_json_line_with_a_limit() {
        assert_eq!(line(&[]), "WIFI SCAN []");
        assert_eq!(
            line(&[("店 \"1\"\n".into(), -50, false)]),
            r#"WIFI SCAN [{"auth":false,"rssi":-50,"ssid":"店 \"1\"\n"}]"#
        );
        let many = line(&vec![ap("x", -1); LINE_MAX + 5]);
        assert_eq!(many.matches("ssid").count(), LINE_MAX);
    }
}
