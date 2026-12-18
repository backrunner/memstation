use super::*;
use crate::memory::evidence::MEMORY_READING_GUIDANCE;
use crate::memory::user_turns::pack_supplemental_turns;

#[test]
fn a_trailing_receipt_needs_both_original_text_and_its_source_label() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        contained: String,
        extra: String,
        #[serde(default)]
        isolated: bool,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/receipt_frame.json"
    )))
    .unwrap();
    let mut failures = Vec::new();
    for (index, c) in cases.into_iter().enumerate() {
        for top_n in [3, 9, 10, 99] {
            let input = SearchInput {
                query: c.query.clone(),
                top_n,
                ..query()
            };
            for (n, when) in [
                (9, Some("2026-02-11T07:42:23+08:00")),
                (105, None),
                (1243, Some("2025-12-31T23:59:00Z")),
            ] {
                // Exercise every alignment in the byte estimate, including
                // C9 to C10 and C99 to C100. No extra word is required.
                for padding in ["", "存", "存档", "已存档"] {
                    let docs = (0..=top_n)
                        .map(|rank| {
                            let v = match rank {
                                0 => &c.contained,
                                1 => "I wrote about the garden.",
                                _ if rank == top_n => &c.extra,
                                _ => "My notes are ready.",
                            };
                            let mut d = exchange(n);
                            d.id = format!("doc{rank}");
                            d.node_id = format!("node:{rank}");
                            d.conversation_id = format!("source{rank}");
                            d.generation_id = "g".into();
                            let line = format!("user: {v}");
                            d.content =
                                format!("{line}\nassistant: I will keep the note in the folder.");
                            if rank == 0 && !padding.is_empty() {
                                d.content.push_str(&"留存记录".repeat(128));
                                d.content.push_str(padding);
                            }
                            d.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] =
                                json!(line.len());
                            d.metadata.insert(
                                "content_hash".into(),
                                json!(hex::encode(Sha256::digest(&d.content))),
                            );
                            d.metadata
                                .insert("source_conversation_revision".into(), json!(1));
                            if let Some(when) = when {
                                d.metadata
                                    .insert("message_times".into(), json!({n.to_string():when}));
                            }
                            d
                        })
                        .collect::<Vec<_>>();
                    let head = &docs[..top_n];
                    let rendered = format!(
                        "{}\n{MEMORY_READING_GUIDANCE}",
                        build_injection_system_prompt(head)
                    );
                    let (text, _) = pack_supplemental_turns(
                        &input,
                        NaiveDate::from_ymd_opt(2026, 2, 19).unwrap(),
                        &docs,
                        head,
                        &rendered,
                        &limits(60_000),
                    );
                    if !c.isolated {
                        assert!(text.contains(&c.extra));
                        assert!(text.contains(&format!(" C{}\n", top_n + 1)));
                    }
                    let exact = estimate_evidence_tokens(&format!("{rendered}{text}"));
                    let compact =
                        |cap| prepare_primary(&input, &mut head.to_owned(), &docs, cap, 0) < cap;
                    if compact(exact) || compact(exact - 1) == c.isolated {
                        failures.push((
                            index,
                            top_n,
                            padding,
                            n,
                            exact,
                            compact(exact),
                            compact(exact - 1),
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn a_single_token_deficit_keeps_the_rest_of_the_original_page() {
    let day = NaiveDate::from_ymd_opt(2026, 2, 16).unwrap();
    let input = SearchInput {
        query: "How much did I spend on concert tickets?".into(),
        top_n: 8,
        ..query()
    };
    let receipt = "I bought concert tickets for $42.";
    for reply in [
        "The office mailed the copy of the invoice with the venue information. ".repeat(3),
        "已核对这次购票用的资料，附件中有场地的位置图和实名登记的注意事项。".repeat(5),
    ] {
        let docs = (0..9)
            .map(|i| {
                let mut d = exchange(3);
                d.generation_id = "g".into();
                d.id = format!("d-{i}");
                d.node_id = format!("node:{i}");
                d.conversation_id = format!("source-{i}");
                let user = format!(
                    "user: {}",
                    match i {
                        0 => "I paid $38 for concert tickets.",
                        8 => receipt,
                        _ => "Could you find the office schedule for this weekend?",
                    }
                );
                d.content = format!("{user}\nassistant: {reply}");
                d.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(user.len());
                d.metadata.insert(
                    "content_hash".into(),
                    json!(hex::encode(Sha256::digest(&d.content))),
                );
                d.metadata
                    .insert("source_conversation_revision".into(), json!(5));
                d.metadata
                    .insert("message_times".into(), json!({"3":"2026-01-16T12:13:00Z"}));
                d
            })
            .collect::<Vec<_>>();
        let head = &docs[..8];
        let ctx = Context {
            pool: ExcerptPool::new(&input, day, &docs, docs.len()),
            evidence: false,
        };
        let full = ctx.render(
            head.to_vec(),
            build_injection_system_prompt(head),
            10000,
            QuotePlan::Expand(&Selection::default()),
        );
        assert!(full.text.contains(receipt));
        let exact = estimate_evidence_tokens(&full.text);
        let cap = exact - 1;
        let prior = cap / 2;
        let desired = prepare_primary(&input, &mut head.to_vec(), &docs, cap, prior);
        assert_eq!(desired, cap - prior);
        let normal = cap.div_ceil(head.len());
        for (same, revision, sequence, proportional) in [
            (true, 5, 5, true),
            (true, 5, 3, false),
            (true, 7, 5, false),
            (false, 5, 5, false),
        ] {
            let mut candidates = docs.to_vec();
            let mut other = exchange(sequence);
            other.generation_id = "g".into();
            other.conversation_id = if same {
                docs[8].conversation_id.clone()
            } else {
                "independent".into()
            };
            other
                .metadata
                .insert("source_conversation_revision".into(), json!(revision));
            candidates.push(other);
            let first = prepare_primary(&input, &mut head.to_vec(), &candidates, cap, 0);
            assert_ne!(first, normal);
            let target = prepare_primary(&input, &mut head.to_vec(), &candidates, cap, prior);
            assert_eq!(
                target == normal,
                proportional,
                "{same} {revision} {sequence} {target} {normal}"
            );
        }
        for (cap, expected) in [(exact, 8), (exact - 1, 7)] {
            let mut primary = head.to_vec();
            let whole = prepare_primary(&input, &mut primary, &docs, cap, 0);
            let selected = pack_injection_memories(&primary, whole);
            let text = build_injection_system_prompt(&selected);
            let view = ctx.render(
                selected,
                text,
                cap,
                QuotePlan::Expand(&Selection::default()),
            );
            assert_eq!(view.records.len(), expected, "{cap} {whole}");
            assert!(view.text.contains(receipt));
            assert!(estimate_evidence_tokens(&view.text) <= cap);
        }
    }
}
