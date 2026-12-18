use super::super::holdings::admit;
use super::*;

#[derive(Deserialize)]
struct Fixture {
    query: String,
    anchor: String,
    opening: String,
    denials: Vec<String>,
    #[serde(rename = "noLink")]
    no_link: Vec<String>,
    missing: String,
    other: String,
    positive: Vec<String>,
    negative: Vec<String>,
}
fn history(f: &Fixture, detail: &str, mode: &str) -> Vec<MemoryDocument> {
    let words = [
        match mode {
            "open" => &f.opening,
            "unsupported" => &f.missing,
            "other-topic" => &f.other,
            _ => f.anchor.as_str(),
        },
        "Can you help me find a suitable arrangement for the rest of my office furniture?",
        "Where can I find instructions for cleaning and maintaining the work surface?",
        "What supplies are helpful for a beginner who is organizing the workshop?",
        "I paid $50 to repair the clock.",
        detail,
    ];
    let mut docs: Vec<_> = words
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let mut doc = exchange(s);
            doc.metadata.remove("message_speakers");
            doc.revision = 2;
            doc.id = format!("doc-{i}");
            doc.node_id = format!("record-{i}");
            doc.conversation_id = format!("account-{i}");
            doc
        })
        .collect();
    let last = docs.last_mut().unwrap();
    if matches!(mode, "open" | "unsupported" | "other-topic") {
        return docs;
    }
    last.conversation_id = "account-0".into();
    let seq = if mode == "long" { 41 } else { 7 };
    last.metadata.insert("start_sequence".into(), json!(seq));
    last.metadata.insert("end_sequence".into(), json!(seq + 1));
    last.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(seq);
    last.metadata.insert(
        "message_times".into(),
        json!({seq.to_string():"2026-06-08T09:10:00+08:00"}),
    );
    match mode {
        "separate" => last.conversation_id = "another".into(),
        "other" => last.user_id = "another".into(),
        "zero" => last.revision = 0,
        "undated" => {
            last.metadata
                .insert("message_times".into(), json!({"invalid":""}));
        }
        "future" => {
            last.metadata.insert(
                "message_times".into(),
                json!({seq.to_string():"2027-06-08T09:10:00+08:00"}),
            );
        }
        "outdated" => {
            last.metadata
                .insert("source_conversation_revision".into(), json!(2));
        }
        "invalid" => last.content.push(' '),
        "partition" => last.partition_id = "private".into(),
        "speaker" => {
            last.metadata
                .insert("message_speakers".into(), json!({seq.to_string():2}));
        }
        "generation" => last.generation_id = "other".into(),
        "unknown" => {
            last.metadata.remove("source_conversation_revision");
        }
        "price" => {
            for d in &mut docs[1..4] {
                d.metadata.insert("message_speakers".into(), json!({"1":1}));
            }
        }
        _ => {}
    }
    docs
}
fn run(f: &Fixture, statement: &str, mode: &str) -> bool {
    let input = SearchInput {
        user_id: "u".into(),
        workspace_id: "w".into(),
        include_segments: true,
        query: f.query.clone(),
        top_n: 8,
        ..Default::default()
    };
    let docs = history(f, statement, mode);
    test_admission(input, &docs, mode)
}
fn test_admission(input: SearchInput, docs: &[MemoryDocument], mode: &str) -> bool {
    let day = NaiveDate::from_ymd_opt(2026, 6, 18).unwrap();
    let pool = ExcerptPool::new(&input, day, docs, docs.len());
    let index = Index::new(&pool);
    let mut turns = collect_turns(&index, &[], 4096, &Selection::default(), false);
    prioritize(&mut turns, &input, index.terms.len());
    let first = turns.iter().position(|t| t.rank == 0).unwrap();
    turns.swap(0, first);
    let prior: Vec<_> = turns.iter().copied().filter(|t| t.rank < 5).collect();
    let numbers = (1..=index.sources.len()).collect::<Vec<_>>();
    let mut groups = select_turns(
        &prior,
        Space {
            words: 2048,
            bytes: 4096,
        },
        &numbers,
        &Selection::default(),
    );
    let space = promotions::text_space(&groups);
    let required = if mode == "committed" {
        Selection::from_positions(prior.iter().map(|t| t.position).collect())
    } else {
        Selection::default()
    };
    let change = admit(
        &pool,
        &index,
        &turns,
        &mut groups,
        &numbers,
        space,
        &required,
    );
    let contains = |rank| {
        groups
            .iter()
            .flat_map(|g| &g.turns)
            .any(|(t, _)| t.rank == rank)
    };
    assert!(contains(0) && contains(4));
    assert_eq!(contains(5), change.is_some());
    if let Some(d) = change {
        assert!(d.after.bytes <= space.bytes && d.after.words <= space.words && d.additions_only);
    } else {
        assert_eq!(
            groups.iter().map(|g| g.turns.len()).sum::<usize>(),
            prior.len()
        );
    }
    contains(5)
}

#[test]
fn count_and_subject_must_belong_to_the_same_author_statement() {
    let mut xs: Vec<Fixture> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/held_items.json"
    )))
    .unwrap();
    let mut bad = vec![];
    for (lang, f) in xs.iter_mut().enumerate() {
        for (expect, texts) in [(true, &f.positive), (false, &f.negative)] {
            for (i, text) in texts.iter().enumerate() {
                for mode in ["ordinary", "open", "unsupported", "other-topic"] {
                    let want = expect && matches!(mode, "ordinary" | "open");
                    if run(f, text, mode) != want {
                        bad.push((lang, i, want, mode));
                    }
                }
            }
        }
        let anchor = f.anchor.clone();
        for (i, s) in f.no_link.iter().enumerate() {
            f.anchor = s.clone();
            if run(f, &f.positive[0], "ordinary") {
                bad.push((lang, i, false, "third-party"));
            }
        }
        f.anchor = anchor;
        for (i, s) in f.denials.iter().enumerate() {
            f.opening = s.clone();
            if run(f, &f.positive[0], "open") {
                bad.push((lang, i, false, "denial"));
            }
        }
        for mode in [
            "long",
            "separate",
            "other",
            "outdated",
            "undated",
            "zero",
            "future",
            "invalid",
            "partition",
            "speaker",
            "generation",
            "unknown",
            "price",
            "committed",
        ] {
            let expected = mode == "long";
            if run(f, &f.positive[0], mode) != expected {
                bad.push((lang, 0, expected, mode));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Links {
    query: String,
    shadow: String,
    visible: String,
    second: String,
    item: String,
    positive: Vec<String>,
    support: Vec<String>,
    negative: Vec<String>,
    bad_support: Vec<String>,
    bad_visible: Vec<String>,
    neutral: Vec<String>,
    qualified: Vec<String>,
}
fn link_forms() -> Links {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/group_links.json"
    )))
    .unwrap()
}
fn contributor(doc: &mut MemoryDocument, value: &str, seq: i32) {
    let dup = exchange(value);
    doc.content = dup.content;
    doc.metadata = dup.metadata;
    doc.metadata.remove("message_speakers");
    doc.metadata.insert("start_sequence".into(), json!(seq));
    doc.metadata.insert("end_sequence".into(), json!(seq + 1));
    doc.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(seq);
    doc.metadata.insert(
        "message_times".into(),
        json!({seq.to_string():"2026-05-18T10:20:00Z"}),
    );
}
fn inventory_group(
    f: &Links,
    visible: &str,
    second: &str,
    last: &str,
    lookup: &str,
    mode: &str,
) -> bool {
    let query = if mode == "concrete" {
        &f.shadow
    } else {
        &f.query
    };
    let original = Fixture {
        query: query.clone(),
        anchor: visible.into(),
        opening: String::new(),
        denials: vec![],
        no_link: vec![],
        missing: String::new(),
        other: String::new(),
        positive: vec![],
        negative: vec![],
    };
    let mut docs = history(&original, last, "ordinary");
    contributor(&mut docs[1], second, 3);
    docs[1].conversation_id = docs[0].conversation_id.clone();
    contributor(&mut docs[2], lookup, 1);
    contributor(&mut docs[3], "I visited the city last week.", 1);
    match mode {
        "generation" => docs[1].generation_id = "old".into(),
        "revision" => {
            docs[1]
                .metadata
                .insert("source_conversation_revision".into(), json!(1));
        }
        "source" => docs[1].conversation_id = "another".into(),
        "same" => {
            contributor(&mut docs[1], second, 1);
        }
        "speaker" => {
            docs[1]
                .metadata
                .insert("message_speakers".into(), json!({"3":2}));
        }
        "private" => docs[1].partition_id = "private".into(),
        "clock" => {
            docs[1]
                .metadata
                .insert("message_times".into(), json!({"3":"not valid"}));
        }
        "future" => {
            docs[1]
                .metadata
                .insert("message_times".into(), json!({"3":"2026-12-01T10:20:00Z"}));
        }
        "origin" => docs[0].conversation_id = "unrelated".into(),
        "other" => docs[1].user_id = "another".into(),
        _ => {}
    }
    let input = SearchInput {
        user_id: "u".into(),
        workspace_id: "w".into(),
        include_segments: true,
        query: query.clone(),
        top_n: 8,
        ..Default::default()
    };
    test_admission(input, &docs, mode)
}

#[test]
fn an_associated_item_needs_two_independent_links_in_one_revision() {
    let f = link_forms();
    let ask = "Which local workshops offer a safe and easy way to transport furniture overseas?";
    let mut bad = vec![];
    for (i, c) in f.positive.iter().enumerate() {
        for (j, t) in f.support.iter().enumerate() {
            if !inventory_group(&f, &f.visible, t, c, ask, "plain") {
                bad.push(("positive", i, j));
            }
        }
    }
    for (i, c) in f.negative.iter().enumerate() {
        if inventory_group(&f, &f.visible, &f.second, c, ask, "plain") {
            bad.push(("claim", i, 0));
        }
    }
    for (i, c) in f.bad_support.iter().enumerate() {
        if inventory_group(&f, &f.visible, c, &f.item, ask, "plain") {
            bad.push(("support", i, 0));
        }
    }
    for (i, c) in f.bad_visible.iter().enumerate() {
        if inventory_group(&f, c, &f.second, &f.item, ask, "plain") {
            bad.push(("visible", i, 0));
        }
    }
    for mode in [
        "concrete",
        "generation",
        "revision",
        "source",
        "same",
        "speaker",
        "private",
        "clock",
        "future",
        "origin",
        "other",
        "committed",
    ] {
        let (v, s) = if mode == "concrete" {
            (
                f.visible.replace("objects", "boats"),
                f.second.replace("objects", "boats"),
            )
        } else {
            (f.visible.clone(), f.second.clone())
        };
        if inventory_group(&f, &v, &s, &f.item, ask, mode) {
            bad.push((mode, 0, 0));
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn relevant_or_personal_inquiries_never_yield_to_an_inventory_report() {
    let f = link_forms();
    let mut bad = vec![];
    for (expected, data) in [(true, &f.neutral), (false, &f.qualified)] {
        for (i, t) in data.iter().enumerate() {
            if inventory_group(&f, &f.visible, &f.second, "I own six objects.", t, "plain")
                != expected
            {
                bad.push((i, expected));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn a_link_does_not_override_request_protections() {
    let f = link_forms();
    let plain = "Does the museum have a place for visitors to store heavy bags?";
    assert!(inventory_group(
        &f, &f.visible, &f.second, &f.item, plain, "plain"
    ));
    for request in &f.qualified {
        assert!(!inventory_group(
            &f, &f.visible, &f.second, &f.item, request, "plain"
        ));
    }
    for witness in &f.bad_support {
        assert!(!inventory_group(
            &f, &f.visible, witness, &f.item, plain, "plain"
        ));
    }
}

#[test]
fn the_retrieval_key_and_literal_modifiers_serve_different_roles() {
    #[derive(Deserialize)]
    struct Variants {
        positive: Vec<String>,
        negative: Vec<String>,
    }
    let variants: Variants = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/link_modifiers.json"
    )))
    .unwrap();
    let mut bad = vec![];
    for (i, (positive, stem)) in variants.positive.iter().zip(&variants.negative).enumerate() {
        let mut f = link_forms();
        f.query = f.query.replace("wooden", positive);
        let visible = f.visible.replace("wooden", positive);
        let support = f.second.replace("wooden", positive);
        let count = f.item.replace("wooden", positive);
        let request =
            "Which local workshops offer a safe and easy way to transport furniture overseas?";
        for (expect, phrase) in [
            (true, count),
            (false, f.item.replace("wooden", stem)),
            (false, f.item.replace("wooden", "unpainted")),
        ] {
            if inventory_group(&f, &visible, &support, &phrase, request, "plain") != expect {
                bad.push((i, expect));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
