use super::super::joint::rebalance;
use super::*;

#[derive(Deserialize)]
struct Fixture {
    query: String,
    concentrated: [String; 4],
    corroborated: Corroborated,
    bridge: String,
    singleton: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Corroborated {
    opening: String,
    selected: [String; 3],
}

#[derive(Deserialize)]
struct Case {
    kind: String,
    gain: bool,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/joint_rebalance.json"
    )))
    .unwrap()
}

fn canonical_turn(conv: &str, seg_idx: i32, seq: i32, text: &str) -> MemoryDocument {
    let mut doc = exchange(text);
    doc.status = "active".into();
    doc.partition_id.clear();
    doc.generation_id = "g".into();
    doc.conversation_id = conv.into();
    let id = segment_id("g", conv, seg_idx);
    doc.node_id = format!("node:segment:{id}");
    doc.id = id;
    doc.metadata.remove("message_speakers");
    doc.metadata.insert("segment_index".into(), json!(seg_idx));
    doc.metadata.insert("start_sequence".into(), json!(seq));
    doc.metadata.insert("end_sequence".into(), json!(seq + 1));
    doc.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(seq);
    doc.metadata.insert(
        "message_times".into(),
        json!({ seq.to_string(): "2026-05-13T07:00:00+08:00" }),
    );
    doc
}

#[test]
fn joint_rebalance_recovers_corroborated_openings_and_bridges_without_dropping_sources_or_terms() {
    let f = fixture();
    let day = NaiveDate::from_ymd_opt(2026, 5, 17).unwrap();
    let short_pad = "quiet morning studio notes ".repeat(5);
    let bg_pad = "quiet afternoon archive shelf entry ".repeat(9);
    let pad_turn = |s: &str| {
        if let Some(stem) = s.strip_suffix('?') {
            format!("{stem} with {short_pad}?")
        } else {
            format!("{s} {short_pad}")
        }
    };

    let mut bad = Vec::new();
    for case in &f.cases {
        let kind = case.kind.as_str();
        let query = if kind == "unique_query_term" {
            format!("{} pages dividers", f.query)
        } else {
            f.query.clone()
        };
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            query,
            include_segments: true,
            top_n: 8,
            ..Default::default()
        };

        let mut c0 = f.concentrated.clone();
        match kind {
            "qualified_followup" => {
                c0[2] = "Can you suggest a clean layout for indexing 14 pages from Friday?".into();
                c0[3] = "Could you help me organize the 12 dividers I own in the binder?".into();
            }
            "declarative_third_turns" => {
                c0[2] = "I arranged the loose pages in the botanical folder.".into();
                c0[3] = "I labeled the blank dividers at the back of the binder.".into();
            }
            _ => {}
        }

        let is_bridge = matches!(kind, "internal_declarative_bridge" | "question_bridge");
        let mut docs = Vec::new();

        // Concentrated conversation c0: sequences 1, 3, 7, 9 selected (leaving sequence 5 gap for bridge test).
        let c0_count = if kind == "no_concentrated_source" {
            2
        } else {
            4
        };
        let c0_seqs = [1, 3, 7, 9];
        for (i, (seq, text)) in c0_seqs.into_iter().zip(&c0).enumerate().take(c0_count) {
            docs.push(canonical_turn("c0", i as i32, seq, &pad_turn(text)));
        }

        // Singleton conversations c2..c8 keep the window above the 512-word full-budget floor
        // while verifying that no <=2-turn conversation is ever evicted.
        for s in 2..=8 {
            docs.push(canonical_turn(
                &format!("c{s}"),
                0,
                1,
                &format!("{} {bg_pad}", f.singleton),
            ));
        }

        // Corroborated conversation c1: 3 follow-up turns (or 2 for insufficient_corroboration).
        if !is_bridge {
            let c1_count = if matches!(
                kind,
                "insufficient_corroboration" | "no_concentrated_source"
            ) {
                2
            } else {
                3
            };
            for (i, text) in f.corroborated.selected.iter().enumerate().take(c1_count) {
                docs.push(canonical_turn(
                    "c1",
                    (i + 2) as i32,
                    5 + 2 * i as i32,
                    &pad_turn(text),
                ));
            }
        }

        // Candidate turn to recover (placed last in docs, omitted from initial allocation).
        let mut candidate = if is_bridge {
            let bridge_text = if kind == "question_bridge" {
                "Can you suggest another folder sleeve for the afternoon notes?"
            } else {
                &f.bridge
            };
            canonical_turn("c0", 4, 5, &pad_turn(bridge_text))
        } else {
            let seg_idx = if kind == "non_initial_segment" { 1 } else { 0 };
            let seq = if kind == "non_initial_segment" { 2 } else { 1 };
            let text = if kind == "unconfirmed_price" {
                format!("{} I paid $45 for admission.", f.corroborated.opening)
            } else {
                f.corroborated.opening.clone()
            };
            canonical_turn("c1", seg_idx, seq, &pad_turn(&text))
        };
        if kind == "named_speaker" {
            candidate
                .metadata
                .insert("message_speakers".into(), json!({ "1": 2 }));
        }
        if kind == "missing_revision" {
            candidate.metadata.remove("source_conversation_revision");
        }
        let target_id = candidate.id.clone();
        docs.push(candidate);

        let pool = ExcerptPool::new(&input, day, &docs, docs.len());
        let index = Index::new(&pool);
        let mut turns = collect_turns(&index, &[], 12 * 1024, &Selection::default(), false);
        prioritize(&mut turns, &input, index.terms.len());
        let target_pos = turns
            .iter()
            .find(|t| t.doc.id == target_id)
            .map(|t| t.position)
            .unwrap();
        let initial_turns: Vec<_> = turns
            .iter()
            .copied()
            .filter(|t| t.position != target_pos)
            .collect();
        let numbers = (1..=index.sources.len()).collect::<Vec<_>>();
        let mut groups = select_turns(
            &initial_turns,
            Space {
                bytes: 12 * 1024,
                words: 4096,
            },
            &numbers,
            &Selection::default(),
        );
        let tight = promotions::text_space(&groups);
        assert!(tight.words >= 512, "{kind}: tight words {}", tight.words);
        let space = if kind == "narrow_budget" {
            Space {
                bytes: tight.bytes,
                words: 400,
            }
        } else {
            tight
        };

        rebalance(&pool, &index, &[], &turns, &mut groups, &numbers, space);

        let after_ids: HashSet<_> = groups
            .iter()
            .flat_map(|g| &g.turns)
            .map(|(t, _)| t.doc.id.as_str())
            .collect();
        let gained = after_ids.contains(target_id.as_str());
        if gained != case.gain {
            bad.push(kind);
        }
        for s in 2..=8 {
            let cid = format!("c{s}");
            assert!(
                groups
                    .iter()
                    .flat_map(|g| &g.turns)
                    .any(|(t, _)| t.doc.conversation_id == cid),
                "{kind}: singleton conversation {cid} dropped"
            );
        }
        let c0_remaining = groups
            .iter()
            .flat_map(|g| &g.turns)
            .filter(|(t, _)| t.doc.conversation_id == "c0")
            .count();
        assert!(c0_remaining >= 2, "{kind}: c0 dropped below 2 turns");
        let used = promotions::text_space(&groups);
        if kind != "narrow_budget" {
            assert!(
                used.bytes <= space.bytes && used.words <= space.words,
                "{kind}: exceeded budget"
            );
        }
    }
    assert!(bad.is_empty(), "unexpected joint rebalance cases: {bad:?}");
}
