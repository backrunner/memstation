//! Query-side spelling equivalents for measured quantities. Seek the same
//! postings on both stores without rewriting the embedding input or source.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use super::{is_cjk, normalize_english_token};

// Avoid one-letter symbols, "in", and single CJK characters. They also
// represent unrelated words, identifiers or parts of longer measurements.
const UNITS: &[&[&str]] = &[
    &["km", "kilometer", "kilometre", "公里", "千米"],
    &["cm", "centimeter", "centimetre", "厘米", "公分"],
    &["mm", "millimeter", "millimetre", "毫米"],
    &["meter", "metre", "公尺"],
    &["mile", "英里"],
    &["yard", "yd", "yds", "英码", "英碼"],
    &["foot", "feet", "ft", "英尺"],
    &["inch", "英寸"],
    &["kg", "kilogram", "公斤", "千克"],
    &["mg", "milligram", "毫克"],
    &["pound", "lb", "lbs", "英磅"],
    &["ounce", "oz", "盎司"],
    &["liter", "litre", "公升"],
    &["ml", "milliliter", "millilitre", "毫升"],
    &["hour", "hr", "hrs", "小时", "小時"],
    &["minute", "min", "mins", "分钟", "分鐘"],
    &["second", "sec", "secs", "秒钟", "秒鐘"],
    &["millisecond", "ms", "毫秒"],
];

const MAX_EXTRA: usize = 12;
static LOOKUP: LazyLock<HashMap<String, usize>> = LazyLock::new(|| {
    let mut lookup = HashMap::new();
    for (id, group) in UNITS.iter().enumerate() {
        for name in *group {
            lookup.insert(normalize_english_token(name), id);
        }
    }
    lookup
});

fn requested_units(query: &str) -> HashSet<usize> {
    let mut found = HashSet::new();
    let mut number = false;
    for word in query
        .split(|c: char| is_cjk(c) || !(c.is_alphanumeric() || c == '_' || c == '-'))
        .filter(|s| !s.is_empty())
    {
        // Preserve codes and acronyms. An ordinal or a body part does not
        // establish a measurement just because a question contains a number.
        let lower = word.to_ascii_lowercase();
        let ambiguous = matches!(lower.as_str(), "second" | "yard" | "foot" | "min" | "sec")
            || matches!(word, "ML" | "HR" | "MS" | "FT" | "MM" | "LB" | "SEC");
        if (!ambiguous || number)
            && let Some(&id) = LOOKUP.get(&normalize_english_token(&lower))
            && UNITS[id].iter().any(|&s| {
                lower == s
                    || lower.strip_suffix('s') == Some(s)
                    || (s == "inch" && lower == "inches")
            })
        {
            found.insert(id);
        }
        number = word.bytes().all(|c| c.is_ascii_digit());
    }
    found
}

fn asks_for_amount(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    lower.bytes().any(|c| c.is_ascii_digit())
        || [
            "how many", "how much", "多少", "几", "幾", "总共", "總共", "合计", "合計",
        ]
        .iter()
        .any(|s| lower.contains(s))
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|s| matches!(s, "total" | "sum" | "combined" | "measured"))
}

pub(super) fn extend(query: &str, terms: &mut Vec<(String, f64)>) {
    if !terms.iter().any(|(s, _)| LOOKUP.contains_key(s)) || !asks_for_amount(query) {
        return;
    }

    let words = requested_units(query);
    let mut expanded = HashSet::new();
    let original = terms.len();
    for i in 0..original {
        let (unit, _) = &terms[i];
        let Some(&id) = LOOKUP.get(unit) else {
            continue;
        };
        let requested = if unit.starts_with(is_cjk) {
            query.match_indices(unit).any(|(i, _)| {
                !matches!(unit.as_str(), "小时" | "小時")
                    || !query[i + unit.len()..].starts_with('候')
            })
        } else {
            words.contains(&id)
        };
        if !requested || !expanded.insert(id) {
            continue;
        }
        // Divide a half-weight allowance among alternative spellings. Keep
        // each literal token at its own weight, even for mixed-unit queries.
        let group = UNITS[id];
        let weight = 0.5 / (group.len() - 1) as f64;
        for form in group {
            let term = normalize_english_token(form);
            if !terms.iter().any(|(t, _)| *t == term) {
                terms.push((term, weight));
                if terms.len() - original >= MAX_EXTRA {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexical::{bm25_lookup_terms, extract_query_term_weights, extract_query_terms};

    fn extras(query: &str) -> Vec<String> {
        let terms = bm25_lookup_terms(query);
        let literal = extract_query_term_weights(query);
        assert_eq!(
            terms
                .iter()
                .filter(|t| !t.alternative)
                .map(|t| (t.text.clone(), t.weight))
                .collect::<Vec<_>>(),
            literal
        );
        assert_eq!(
            terms.iter().map(|t| &t.text).collect::<HashSet<_>>().len(),
            terms.len()
        );
        assert!(terms.len() <= literal.len() + MAX_EXTRA);
        terms
            .into_iter()
            .filter(|t| t.alternative)
            .map(|t| {
                assert!(t.weight > 0.0 && t.weight <= 0.5);
                t.text
            })
            .collect()
    }

    #[test]
    fn spelling_variants_are_bounded_and_never_change_the_literal_terms() {
        for (query, target) in [
            ("How many millilitres?", "ml"),
            ("What is the total in kilograms?", "公斤"),
            ("運動了幾小時？", "hour"),
            ("游泳一共几公里？", "km"),
            ("2 ft", "feet"),
            ("How many centimeters?", "centimetre"),
            ("How much is 14 mg?", "毫克"),
        ] {
            let posting = normalize_english_token(target);
            assert!(extras(query).contains(&posting), "{query}");
            assert!(!extract_query_terms(query).contains(&posting));
        }
        assert_eq!(extras("How many kilograms, kg, 公斤 and 千克?").len(), 0);
        assert_eq!(
            extras("Total km cm mm kg ml mg hours yards feet inches").len(),
            MAX_EXTRA
        );
        assert!(!extras("How many kilometers?").iter().any(|x| x == "mile"));
    }

    #[test]
    fn codes_nonquantitative_questions_and_ambiguous_words_stay_literal() {
        for q in [
            "Did we meet at the yard?",
            "How many visitors in the second room?",
            "How many ML models are in HR?",
            "TK-kg-12",
            "How many foot injuries?",
            "How many hoursWorked items?",
            "How much time for km_count?",
            "小时候我去过几次？",
            "How many times was I late?",
            "A 2023 report on pounding waves",
        ] {
            assert!(extras(q).is_empty(), "{q}");
        }
    }
}
