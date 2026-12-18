use super::{duplicates::segment, *};

#[derive(serde::Deserialize)]
struct Growth {
    query: String,
    turns: Vec<String>,
    denied: String,
    grow: Vec<usize>,
    extra: Vec<String>,
}

fn excerpt(id: usize, text: &str) -> MemoryDocument {
    let mut doc = segment(id, text, "All right.", false);
    let seq = match id {
        1 => 3,
        7 => 7,
        _ => return doc,
    };
    doc.conversation_id = "thread-0".into();
    doc.metadata.insert("start_sequence".into(), json!(seq));
    doc.metadata.insert("end_sequence".into(), json!(seq + 1));
    doc.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(seq);
    doc.metadata.get_mut("assistant_turn_spans").unwrap()[0]["sequence"] = json!(seq + 1);
    doc.metadata.insert("message_times".into(),json!({seq.to_string():"2026-03-01T08:00:00+08:00",(seq+1).to_string():"2026-03-01T08:00:01+08:00"}));
    doc
}

#[test]
fn widening_does_not_reclaim_a_supported_count_for_a_shorter_request() {
    let fixture: Growth = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/inventory_growth.json"
    )))
    .unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();
    let input = SearchInput {
        top_n: 8,
        query: fixture.query.clone(),
        ..query()
    };
    for evidence in [true, false] {
        let mut exercised = 0;
        let mut violations = vec![];
        for tail in fixture.extra.iter().map(Some).chain([None]) {
            let statement = format!("{}{}", fixture.turns[7], tail.map_or("", |s| s.as_str()));
            let allowed = tail.is_some();
            let target = if allowed { &statement } else { &fixture.denied };
            let mut docs = fixture
                .turns
                .iter()
                .enumerate()
                .map(|(i, t)| excerpt(i, t))
                .collect::<Vec<_>>();
            docs[7] = excerpt(7, target);
            let ctx = Context {
                pool: ExcerptPool::new(&input, day, &docs, docs.len()),
                evidence,
            };
            let render = |size| {
                ctx.render(
                    Vec::new(),
                    String::new(),
                    size,
                    QuotePlan::Expand(&Selection::default()),
                )
            };
            for size in (160..=330).step_by(2) {
                let mut narrow = render(size);
                if narrow.text.contains(target) || !narrow.text.contains(&fixture.turns[4]) {
                    continue;
                }
                ctx.complete_inventory(&mut narrow, size, None);
                if !narrow.text.contains(target) {
                    continue;
                }
                assert!(allowed);
                assert!(narrow.text.contains(&fixture.turns[4]));
                for bump in &fixture.grow {
                    let mut next = render(size);
                    ctx.expand(&mut next, &mut [], &[], &[], size + bump);
                    let mut ordinary = ctx.pool.views(&next.quotes);
                    ordinary.extend(next.records.clone());
                    ctx.complete_inventory(&mut next, size + bump, Some(&narrow.quotes));
                    exercised += 1;
                    if !next.text.contains(target) {
                        violations.push((size, *bump));
                    }
                    assert!(next.text.contains(&fixture.turns[4]));
                    assert!(estimate_evidence_tokens(&next.text) <= size + bump);
                    for i in [5, 6] {
                        let turn = &fixture.turns[i];
                        assert!(
                            !next.text.contains(turn)
                                || narrow.text.contains(turn)
                                || ordinary.iter().any(|d| d.content.contains(turn))
                        );
                    }
                }
            }
        }
        assert!(exercised > 0);
        assert!(
            violations.is_empty(),
            "{} of {exercised} lost the count: {:?}",
            violations.len(),
            violations.first()
        );
    }
}
