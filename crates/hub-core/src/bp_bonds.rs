//! 血圧計として登録 (ボンド) した機器の一覧。純粋ロジック。
//!
//! **機種ごとに 1 台**: 同じ機種をペアリングしたら前の 1 台と入れ替え、別の機種の登録は残す。
//! 「ボンドされているか」の真偽はここに持たず、NimBLE のボンド一覧と突き合わせて毎回決める
//! ([`any_bonded`]、Refs #249)。

/// 覚えておく台数の上限 (NimBLE の `CONFIG_BT_NIMBLE_MAX_BONDS` と同じ)
pub const MAX_BONDS: usize = 8;
/// 機種名の長さの上限 [byte]
const MODEL_MAX: usize = 24;
/// NVS に置く形の最大の長さ
pub const ENCODED_MAX: usize = MAX_BONDS * (7 + MODEL_MAX);

/// 登録した 1 台
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BpBond {
    /// NimBLE native の little endian 6 B
    pub addr: [u8; 6],
    /// 機種 ([`model_of`])。分からなければ空 (前の版の記録・ニプロ機)。空どうしは入れ替えない
    pub model: String,
}

/// 機器が名乗る名前 (GAP の Device Name) から機種を決める。`HEM-7600T` のような機種名は
/// そのまま、`BLESmart_<機種コード 8 桁><MAC>` は機種コードだけを使う (MAC は 1 台ごとに違う)
pub fn model_of(name: &str) -> Option<String> {
    let name = name.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let model = match name.get(..9) {
        Some(p) if p.eq_ignore_ascii_case("blesmart_") => name.get(9..17)?,
        _ => name,
    };
    let model: String = model.chars().filter(char::is_ascii_graphic).take(MODEL_MAX).collect();
    (!model.is_empty()).then_some(model)
}

/// 1 台を登録する。返すのは、入れ替え・上限で一覧から外れた機器のアドレス (ボンドも外す)。
/// `model` が `None` なら、登録済みの機器の機種はそのまま残す
pub fn register(list: &mut Vec<BpBond>, addr: [u8; 6], model: Option<&str>) -> Vec<[u8; 6]> {
    let known = list.iter().position(|b| b.addr == addr);
    let Some(model) = model.or(known.is_none().then_some("")) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    list.retain(|b| {
        let replaced = b.addr != addr && !model.is_empty() && b.model == model;
        if replaced {
            removed.push(b.addr);
        }
        !replaced && b.addr != addr
    });
    if list.len() >= MAX_BONDS {
        removed.push(list.remove(0).addr);
    }
    list.push(BpBond {
        addr,
        model: model.to_string(),
    });
    removed
}

/// 登録した機器のどれか 1 台でも、NimBLE のボンド一覧にまだ居るか。
/// アドレスは 6 B だけを比べる (`BLEAddress` の `==` と同じ)
pub fn any_bonded(list: &[BpBond], bonded: &[[u8; 6]]) -> bool {
    list.iter().any(|b| bonded.contains(&b.addr))
}

/// NVS に置く形: 1 台ごとに `アドレス 6, 機種の長さ 1, 機種`
pub fn encode(list: &[BpBond]) -> Vec<u8> {
    let mut out = Vec::new();
    for b in list {
        out.extend_from_slice(&b.addr);
        out.push(b.model.len() as u8);
        out.extend_from_slice(b.model.as_bytes());
    }
    out
}

/// [`encode`] の逆。壊れた所から先は捨てる
pub fn decode(mut raw: &[u8]) -> Vec<BpBond> {
    let mut list = Vec::new();
    while let Some((head, rest)) = raw.split_first_chunk::<7>() {
        let len = usize::from(head[6]);
        let Some(model) = rest.get(..len) else {
            break;
        };
        list.push(BpBond {
            addr: [head[0], head[1], head[2], head[3], head[4], head[5]],
            model: String::from_utf8_lossy(model).into_owned(),
        });
        raw = &rest[len..];
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 6] = [1; 6];
    const B: [u8; 6] = [2; 6];
    const C: [u8; 6] = [3; 6];

    #[test]
    fn model_comes_from_the_device_name() {
        assert_eq!(model_of("HEM-7600T").as_deref(), Some("HEM-7600T"));
        assert_eq!(model_of(" HEM-7600T \0").as_deref(), Some("HEM-7600T"));
        assert_eq!(
            model_of("BLESmart_000000A1F8B3719433A1").as_deref(),
            Some("000000A1")
        );
        assert_eq!(
            model_of("BLEsmart_000000A1F8B371940000").as_deref(),
            Some("000000A1")
        );
        assert_eq!(model_of("BLESmart_00"), None);
        assert_eq!(model_of("  "), None);
        assert_eq!(model_of(&"x".repeat(40)).map(|m| m.len()), Some(MODEL_MAX));
    }

    #[test]
    fn one_device_per_model() {
        let mut l = Vec::new();
        assert!(register(&mut l, A, Some("HEM-7600T")).is_empty());
        // 別の機種は足す
        assert!(register(&mut l, B, Some("HEM-6231T")).is_empty());
        assert_eq!(l.len(), 2);
        // 同じ機種の別の 1 台は入れ替える。ほかの機種は残る
        assert_eq!(register(&mut l, C, Some("HEM-7600T")), [A]);
        assert_eq!(l.iter().map(|b| b.addr).collect::<Vec<_>>(), [B, C]);
        // 同じ 1 台のやり直しは何も外さない
        assert!(register(&mut l, C, Some("HEM-7600T")).is_empty());
        assert_eq!(l.len(), 2);
    }

    #[test]
    fn unknown_models_do_not_replace_each_other() {
        let mut l = Vec::new();
        assert!(register(&mut l, A, None).is_empty());
        assert!(register(&mut l, B, None).is_empty());
        assert_eq!(l.len(), 2);
        // 機種が後から分かったら入れ、次に機種なしで見ても消さない
        assert!(register(&mut l, A, Some("HEM-7600T")).is_empty());
        let before = l.clone();
        assert!(register(&mut l, A, None).is_empty());
        assert_eq!(l, before);
        assert!(l.contains(&BpBond {
            addr: A,
            model: "HEM-7600T".into()
        }));
    }

    #[test]
    fn oldest_is_dropped_over_the_limit() {
        let mut l = Vec::new();
        for i in 0..MAX_BONDS as u8 {
            assert!(register(&mut l, [i; 6], None).is_empty());
        }
        assert_eq!(register(&mut l, [99; 6], None), [[0; 6]]);
        assert_eq!(l.len(), MAX_BONDS);
    }

    #[test]
    fn bonded_when_any_registered_device_is_still_bonded() {
        let mut l = Vec::new();
        assert!(!any_bonded(&l, &[A]));
        register(&mut l, A, None);
        register(&mut l, B, None);
        assert!(any_bonded(&l, &[B, C]));
        assert!(!any_bonded(&l, &[C]));
        assert!(!any_bonded(&l, &[]));
    }

    #[test]
    fn stored_form_round_trips() {
        let mut l = Vec::new();
        register(&mut l, A, Some("HEM-7600T"));
        register(&mut l, B, None);
        let raw = encode(&l);
        assert_eq!(decode(&raw), l);
        assert!(decode(&[]).is_empty());
        // 途中で切れていたら、読めた分だけ
        assert_eq!(decode(&raw[..raw.len() - 1]), l[..1]);
        assert!(decode(&raw[..10]).is_empty());
    }
}
