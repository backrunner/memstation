use super::*;

fn history(length: usize) -> (Vec<MemoryDocument>, String, Vec<String>) {
    let report = format!(
        "I passed the advanced navigation exam after my sailing course last Saturday. {}",
        "We submitted the assignments at the local marina before taking the ferry back to school. "
            .repeat(length)
    );
    let mut quotes = vec![
        concat!(
            "I completed the introductory sailing course last Tuesday ",
            "and received my first certificate."
        )
        .to_owned(),
    ];
    for k in 0..8 {
        quotes.push(format!(
            "I reviewed my introductory sailing course records last week \
             and filed document {k} with the local office."
        ));
    }

    for topic in [
        "office",
        "front desk",
        "cafeteria",
        "lobby",
        "hall",
        "harbor",
        "car park",
        "gift shop",
        "boat",
    ] {
        quotes.push(format!(
            "Can you look up the sailing handbook at the {topic} and let me know the details?"
        ));
    }
    quotes.insert(14, report.clone());
    quotes.push("Can you check the map?".into());
    quotes.push("I paid $25 for tea.".into());
    let docs = quotes
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let seq = if *text == report {
                5
            } else if i == 1 {
                3
            } else {
                1
            };
            let mut d = exchange(seq);
            d.node_id = format!("part-{i}");
            d.id = format!("cell-{i}");
            d.conversation_id = if seq != 1 {
                "s0".into()
            } else {
                format!("s{i}")
            };
            d.generation_id = "cycle".into();
            d.partition_id = "common".into();
            let user = format!("user: {text}");
            d.content = format!("{user}\nassistant: Noted.");
            d.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(user.len());
            d.metadata.insert(
                "content_hash".into(),
                json!(hex::encode(Sha256::digest(&d.content))),
            );
            d.metadata
                .insert("source_conversation_revision".into(), json!(7));
            d.metadata.insert(
                "message_times".into(),
                json!({seq.to_string():"2026-04-08T09:41:00Z"}),
            );
            d
        })
        .collect();
    (docs, report, quotes)
}
#[test]
fn expanding_from_a_complementary_report_cannot_introduce_unrelated_exchanges() {
    let mut input = query();
    input.top_n = 8;
    input.query="How many days passed between my introductory sailing course and my advanced navigation exam?".into();
    let day = NaiveDate::from_ymd_opt(2026, 5, 20).unwrap();
    let mut costs = vec![];
    let mut promoted = 0;
    let mut restored = 0;
    for length in [3, 5, 7, 9] {
        let (docs, report, quotes) = history(length);
        let mut original = docs.clone();
        for doc in &mut original {
            doc.metadata.remove("source_conversation_revision");
        }
        let context = |items| Context {
            pool: ExcerptPool::new(&input, day, items, docs.len()),
            evidence: true,
        };
        let source = context(&original);
        let next = context(&docs);
        for size in (386..1010).step_by(11) {
            let render = |c: &Context<'_>| {
                c.render(
                    Vec::new(),
                    String::new(),
                    size,
                    QuotePlan::Expand(&Selection::default()),
                )
            };
            let chosen = render(&next);
            if chosen.quotes.expansion_base().is_none() {
                continue;
            }
            assert!(chosen.text.contains(&report));
            promoted += 1;
            for delta in [0, 1, 8, 18, 41, 63, 97, 300, 1536] {
                let mut control = render(&source);
                let mut candidate = render(&next);
                let cap = size + delta;
                if delta > 0 {
                    source.try_expand(&mut control, &[], &[], cap, cap);
                    next.try_expand(&mut candidate, &[], &[], cap, cap);
                }
                let introduced = quotes
                    .iter()
                    .enumerate()
                    .filter(|(_, q)| {
                        **q != report
                            && candidate.text.contains(q.as_str())
                            && !control.text.contains(q.as_str())
                    })
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>();
                if !introduced.is_empty()
                    || !candidate.text.contains(&report)
                    || !candidate.text.contains(&quotes[0])
                    || estimate_evidence_tokens(&candidate.text) > cap
                {
                    costs.push((length, size, delta, introduced));
                }
                if delta == 1536 && candidate.text == control.text {
                    restored += 1;
                }
            }
        }
    }
    assert!(
        promoted > 0 && restored == promoted,
        "promoted {promoted} restored {restored}"
    );
    assert!(
        costs.is_empty(),
        "changes {} {:?}",
        costs.len(),
        &costs[..costs.len().min(4)]
    );
}
