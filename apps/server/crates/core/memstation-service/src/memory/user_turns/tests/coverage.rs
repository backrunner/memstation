use super::super::coverage::admit;
use super::*;

#[derive(Deserialize)]
struct Fixture {
    query: String,
    support: String,
    candidate: String,
    inquiries: [String; 2],
    charge: String,
    cases: Vec<Case>,
    keep: Vec<String>,
    yieldable: Vec<String>,
}

#[derive(Deserialize)]
struct Case {
    kind: String,
    gain: bool,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/topic_coverage.json"
    )))
    .unwrap()
}

fn records(f: &Fixture, kind: &str) -> Vec<MemoryDocument> {
    let report = match kind {
        "quoted" => format!("She wrote: “{}”", f.candidate),
        "question" => format!("{}?", f.candidate.trim_end_matches('.')),
        "hypothetical" => format!("Suppose {}", f.candidate),
        "negative" => f.candidate.replace("I passed", "I never passed"),
        "with_charge" => format!("{} I also paid $60.", f.candidate),
        "no_link" => f.candidate.replace("the sailing course", "a workshop"),
        "topic_in_question" => concat!(
            "I completed another sailing course. ",
            "Can you recommend an advanced navigation exam?"
        )
        .into(),
        "no_gain" => concat!(
            "I attended my introductory sailing course last Saturday with a colleague, ",
            "and I took the same road back to the old school before heading to the station."
        )
        .into(),
        _ => f.candidate.clone(),
    };
    let other = match kind {
        "dates" => "Could you help with my trip in December 2026?",
        "numbers" => "Could you help label 12 photos from our trip?",
        "choice" => "I prefer a small group. Can you help with that?",
        "statement" => "I found my backpack. Can you recommend a bag?",
        "related_lookup" => "Can you help me prepare for the introductory sailing course?",
        _ => &f.inquiries[1],
    };
    let support = if kind == "different_report" {
        "I opened the boxes. Can you help with my sailing course?"
    } else {
        &f.support
    };
    let mut docs: Vec<_> = [support, &report, &f.inquiries[0], other, &f.charge]
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let mut doc = exchange(text);
            doc.id = format!("d{i}");
            doc.node_id = format!("node:{i}");
            doc.conversation_id = format!("c{i}");
            doc.metadata.remove("message_speakers");
            doc
        })
        .collect();

    if kind != "separate" {
        let time = if kind == "different_offset" {
            "2026-05-16T09:00:00-05:00"
        } else {
            "2026-05-13T07:00:00+08:00"
        };
        docs[1].conversation_id = "c0".into();
        let metadata = &mut docs[1].metadata;
        metadata.insert("start_sequence".into(), json!(3));
        metadata.insert("end_sequence".into(), json!(4));
        metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(3);
        metadata.insert("message_times".into(), json!({"3":time}));
    }

    match kind {
        "named" => {
            docs[1]
                .metadata
                .insert("message_speakers".into(), json!({"3":2}));
        }
        "named_lookup" => {
            docs[3]
                .metadata
                .insert("message_speakers".into(), json!({"1":1}));
        }
        "different_generation" => docs[1].generation_id = "other".into(),
        "different_partition" => docs[1].partition_id = "private".into(),
        "foreign_lookup" => docs[3].partition_id = "private".into(),
        "other_user" => docs[1].user_id = "foreign".into(),
        "missing_revision" | "unverified_lookup" => {
            let i = if kind == "missing_revision" { 1 } else { 3 };
            docs[i].metadata.remove("source_conversation_revision");
        }
        "different_revision" => {
            docs[1]
                .metadata
                .insert("source_conversation_revision".into(), json!(4));
        }
        "unverified" => docs[1].content.push(' '),
        _ => {}
    }
    docs
}

#[test]
fn a_long_report_needs_support_and_must_win_under_both_actual_limits() {
    let f = fixture();
    let input = SearchInput {
        user_id: "u".into(),
        workspace_id: "w".into(),
        query: f.query.clone(),
        include_segments: true,
        top_n: 8,
        ..Default::default()
    };
    let day = NaiveDate::from_ymd_opt(2026, 5, 17).unwrap();
    let mut bad = vec![];
    for c in &f.cases {
        let kind = c.kind.as_str();
        let docs = records(&f, kind);
        let pool = ExcerptPool::new(&input, day, &docs, docs.len());
        let index = Index::new(&pool);
        let mut turns = collect_turns(&index, &[], 4096, &Selection::default(), false);
        prioritize(&mut turns, &input, index.terms.len());
        let pos = |id: &str| turns.iter().find(|t| t.doc.id == id).map(|t| t.position);
        let extra = pos("d1");
        let lookup = pos("d3").unwrap();
        let shown: Vec<_> = turns
            .iter()
            .copied()
            .filter(|t| Some(t.position) != extra)
            .collect();
        let numbers = (1..=index.sources.len()).collect::<Vec<_>>();
        let base = select_turns(
            &shown,
            Space {
                bytes: 4096,
                words: 1024,
            },
            &numbers,
            &Selection::default(),
        );
        let size = promotions::text_space(&base);
        let required = if kind == "prior" {
            Selection::from_positions(vec![lookup])
        } else {
            Selection::default()
        };
        if kind == "leading" {
            let i = turns.iter().position(|t| t.position == lookup).unwrap();
            turns.swap(i, 0);
        }
        let mut groups = base;
        let space = match kind {
            "narrow" => Space { bytes: 90, ..size },
            "no_room" => Space { words: 8, ..size },
            _ => size,
        };
        let result = admit(
            &pool,
            &index,
            &turns,
            &mut groups,
            &numbers,
            space,
            &required,
        );
        let contains = |id: &str| {
            groups
                .iter()
                .flat_map(|g| &g.turns)
                .any(|(t, _)| t.doc.id == id)
        };
        if result.is_some() != c.gain || contains("d1") != c.gain {
            bad.push(kind);
        }
        assert!(contains("d0") && contains("d4"), "{kind}");
        if let Some(d) = result {
            assert_eq!(d.before.bytes, size.bytes);
            assert_eq!(d.before.words, size.words);
            assert!(d.after.bytes <= space.bytes && d.after.words <= space.words);
            assert!(d.original.contains(&lookup));
        } else {
            assert!(contains("d2") && contains("d3"), "{kind}");
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn preserve_specific_follow_ups_and_unrelated_statements_under_pressure() {
    let f = fixture();
    let input = SearchInput {
        user_id: "u".into(),
        workspace_id: "w".into(),
        query: f.query.clone(),
        include_segments: true,
        top_n: 8,
        ..Default::default()
    };
    let day = NaiveDate::from_ymd_opt(2026, 5, 17).unwrap();
    let mut bad = vec![];
    for (expected, list) in [(false, &f.keep), (true, &f.yieldable)] {
        for (i, text) in list.iter().enumerate() {
            let mut doc = exchange(text);
            doc.metadata.remove("message_speakers");
            let docs = [doc];
            let pool = ExcerptPool::new(&input, day, &docs, docs.len());
            let index = Index::new(&pool);
            let turns = collect_turns(&index, &[], 4096, &Selection::default(), false);
            if super::super::coverage::inquiry(&turns[0]) != expected {
                bad.push((i, expected));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
