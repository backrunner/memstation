use super::*;

#[test]
fn evidence_cost_includes_all_whitespace_and_utf8_bytes() {
    #[derive(Deserialize)]
    struct Case {
        text: String,
        words: usize,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../../../../tests/eval/testdata/evidence_words.json"
    ))
    .unwrap();
    for case in cases {
        assert_eq!(case.text.split_whitespace().count(), case.words);
        assert_eq!(
            estimate_evidence_tokens(&case.text),
            (2 * case.words).max(case.text.len().div_ceil(4))
        );
    }
}

#[test]
fn evidence_cost_matches_standard_word_boundaries() {
    let verify = |s: &str| {
        let words = s.split_whitespace().count();
        assert_eq!(word_count(s), words);
        assert_eq!(
            estimate_evidence_tokens(s),
            (words * 2).max(s.len().div_ceil(4)),
            "{s:?}"
        );
    };
    for a in 0..=127u8 {
        for b in 0..=127u8 {
            verify(std::str::from_utf8(&[a, b]).unwrap());
        }
    }
    for c in char::MIN..=char::MAX {
        if c.is_whitespace() {
            verify(&format!("a{c}b"));
        }
    }
    for n in 0..=128 {
        let mut text = "x".repeat(n);
        text.push_str(" \tq\u{b}r");
        verify(&text);
    }
}

#[test]
fn guidance_must_fit_both_budgets_including_footer() {
    use crate::memory::user_turns::supplement_injection;
    use memstation_domain::SearchInput;

    for body in ["first".to_owned(), "a\u{b}b ".repeat(200), "字".repeat(512)] {
        let base = format!("{body}{MEMORY_FOOTER}");
        let guided = format!("{body}\n{MEMORY_READING_GUIDANCE}{MEMORY_FOOTER}");
        let cost = estimate_evidence_tokens(&guided);
        for max_bytes in [guided.len() - 1, guided.len(), guided.len() + 1] {
            for max_estimated_tokens in [0, cost - 1, cost, cost + 1] {
                let opts = EvidenceOptions {
                    max_bytes,
                    max_estimated_tokens,
                    ..Default::default()
                };
                let mut prompt = base.clone();
                supplement_injection(
                    &SearchInput::default(),
                    &[],
                    &mut Vec::new(),
                    &mut prompt,
                    &opts,
                    None,
                );
                let fits = max_bytes >= guided.len() && max_estimated_tokens >= cost;
                assert_eq!(&prompt, if fits { &guided } else { &base });
            }
        }
    }
}
