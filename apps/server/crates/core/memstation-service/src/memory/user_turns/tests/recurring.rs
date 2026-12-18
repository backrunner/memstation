use super::*;

#[test]
fn recurring_reports_need_distinct_sources_and_a_shared_subject() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        first: String,
        next: String,
        timing: String,
        #[serde(default)]
        change: String,
        first_clock: Option<String>,
        clock: Option<String>,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/recurring_reports.json"
    )))
    .unwrap();
    let mut failed = Vec::new();
    for (i, c) in cases.into_iter().enumerate() {
        let make = |id: &str, body: &str| {
            let mut d = exchange(body);
            d.id = id.into();
            d.node_id = format!("node:{id}");
            d.conversation_id = id.into();
            d.metadata.remove("message_speakers");
            d.metadata.insert(
                "message_times".into(),
                json!({"1":c.first_clock.as_deref().unwrap_or("2026-04-03T07:00:00+08:00")}),
            );
            d
        };
        let mut left = make("left", &c.first);
        let mut right = make("right", &c.next);
        if let Some(t) = c.clock {
            right
                .metadata
                .insert("message_times".into(), json!({"1":t}));
        }
        match c.change.as_str() {
            "" | "assistant-after" => {}
            "same" => right.conversation_id = "left".into(),
            "shared-revision" => {
                right.conversation_id = "left".into();
                right
                    .metadata
                    .insert("source_conversation_revision".into(), json!(31));
            }
            "other-generation" => right.generation_id = "g2".into(),
            "other-partition" => right.partition_id = "p2".into(),
            "empty-gen" => right.generation_id.clear(),
            "missing-revision" => {
                right.metadata.remove("source_conversation_revision");
            }
            "missing-head-revision" => {
                left.metadata.remove("source_conversation_revision");
            }
            "empty-time" => {
                right.metadata.remove("message_times");
            }
            "workspace" => right.workspace_id = "other".into(),
            "agent" => right.user_id = "other".into(),
            "speaker" => {
                right
                    .metadata
                    .insert("message_speakers".into(), json!({"1":3}));
            }
            "tamper" => right.content.push_str(" other"),
            "invalid-actor" => {
                right
                    .metadata
                    .insert("message_speakers".into(), json!({"1":null}));
            }
            "empty-id" => right.conversation_id.clear(),
            other => panic!("{other}"),
        }
        let requested = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            include_segments: true,
            query: c.query,
            top_n: 1,
            ..Default::default()
        };
        let docs = [left, right];
        let pool = ExcerptPool::new(
            &requested,
            NaiveDate::from_ymd_opt(2026, 5, 13).unwrap(),
            &docs,
            docs.len(),
        );
        let index = Index::new(&pool);
        let target = if c.timing != "never" {
            HashSet::from([0, 1])
        } else {
            HashSet::new()
        };
        if index.repeated != target {
            failed.push((i, c.timing, c.change, index.repeated.len(), target.len()));
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}
#[test]
fn an_activity_only_trades_places_with_an_unprotected_lookup() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        first: String,
        next: String,
        lookup: String,
        charge: String,
        mode: String,
        show: bool,
        require: bool,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/report_selection.json"
    )))
    .unwrap();
    let mut failed = Vec::new();
    for (i, c) in cases.into_iter().enumerate() {
        let docs = (0..32)
            .map(|rank| {
                let text = match rank {
                    0 => &c.first,
                    31 => &c.next,
                    30 => &c.charge,
                    _ => &c.lookup,
                };
                let mut doc = exchange(text);
                doc.id = format!("doc{rank}");
                doc.node_id = format!("node:{rank}");
                doc.conversation_id = format!("source{rank}");
                if c.mode != "speaker" || rank == 0 || rank >= 30 {
                    doc.metadata.remove("message_speakers");
                }
                doc.metadata
                    .insert("message_times".into(), json!({"1":"2026-04-08T12:45:00Z"}));
                doc
            })
            .collect::<Vec<_>>();
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            include_segments: true,
            top_n: 8,
            query: c.query,
            ..Default::default()
        };
        let date = NaiveDate::from_ymd_opt(2026, 5, 10).unwrap();
        let base = ExcerptPool::new(&input, date, &docs, docs.len());
        let mut index = Index::new(&base);
        index.repeated.clear();
        base.index.set(index).ok().unwrap();
        let pool = ExcerptPool::new(&input, date, &docs, docs.len());
        let mut changed = 0;
        let prior = Selection::default();
        for budget in (310..=1160).step_by(17) {
            let opts = EvidenceOptions {
                max_bytes: budget,
                max_estimated_tokens: budget.div_ceil(4),
                ..Default::default()
            };
            let render = |p: &ExcerptPool<'_>, plan| pack_turns(p, &[], "", &opts, plan);
            let (before, old) = render(&base, QuotePlan::Expand(&prior));
            let plan = if c.mode == "retained" {
                QuotePlan::Retain(&old)
            } else {
                QuotePlan::Expand(&prior)
            };
            let (text, current) = render(&pool, plan);
            let views = pool.views(&current);
            let mut good = text.len() <= opts.max_bytes
                && estimate_evidence_tokens(&text) <= opts.max_estimated_tokens
                && views.iter().any(|d| d.node_id == "node:31") == text.contains(&c.next);
            if old.visible != current.visible {
                changed += 1;
                let additions = current
                    .visible
                    .iter()
                    .copied()
                    .filter(|p| !old.contains(*p))
                    .collect::<Vec<_>>();
                good &= additions == [31]
                    && c.show
                    && current.contains(0)
                    && !old.contains(31)
                    && old.contains(30) == current.contains(30)
                    && text.contains(&c.first)
                    && text.contains(&c.next)
                    && text.contains(&c.charge) == before.contains(&c.charge);
            }
            if !good {
                failed.push((i, c.mode.clone(), budget, old.visible, current.visible));
                break;
            }
        }
        if c.require && changed == 0 {
            failed.push((i, c.mode, 0, vec![], vec![]));
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}
