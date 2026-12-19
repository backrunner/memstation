use super::*;

#[test]
fn requested_period_protects_the_subject_and_the_original_claims() {
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/period_coverage.json"
    )))
    .unwrap();
    let mut failures = Vec::new();
    for case in cases {
        let flag = case["change"].as_str().unwrap_or("");
        let (query, first, prompt) = match flag {
            "now" | "partial" => (
                if flag == "now" {
                    "请回顾我这个月的灯塔徒步。"
                } else {
                    "请回顾我这个月底的灯塔徒步。"
                },
                "我昨天完成了灯塔徒步，经过了西边的入口。",
                "请帮忙整理这次灯塔徒步的装备清单好吗？",
            ),
            "zh" => (
                "请回顾我上个月的灯塔徒步。",
                "我昨天完成了灯塔徒步，经过了西边的入口。",
                "请帮忙整理这次灯塔徒步的装备清单好吗？",
            ),
            "tw" => (
                "請回顧我上個月的燈塔徒步。",
                "我昨天完成了燈塔徒步，經過了西邊的入口。",
                "請幫忙整理這次燈塔徒步的裝備清單好嗎？",
            ),
            _ => (
                if flag == "no_window" {
                    "Describe the lighthouse hike."
                } else {
                    "Describe the lighthouse hike last month."
                },
                "I completed the lighthouse hike yesterday at the western entrance.",
                "Can you help me prepare a packing list for the lighthouse hike?",
            ),
        };
        let prompt = case["prompt"].as_str().unwrap_or(prompt);
        // A full account cannot fit in a reserved slot for a short follow-up.
        let mut account = case["text"].as_str().unwrap().to_owned();
        if !matches!(flag, "zh" | "tw" | "now" | "partial") {
            account.push_str(" The road past the little cabins by the lake is narrow and lined with oak trees that turn yellow as the seasons change.");
        }
        let detail = account.as_str();
        let other = case["other"].as_str();
        let keep = case["keep"].as_str();
        let snippets = (0..24)
            .map(|rank| {
                let text = match (rank, keep, other) {
                    (0, _, _) => first,
                    (3, Some(request), _) => request,
                    (22, _, Some(account)) => account,
                    (23, _, _) => detail,
                    _ if flag == "statements" => {
                        "I prepared maps and rain boots for the lighthouse hike last month."
                    }
                    _ => prompt,
                };
                let mut d = exchange(text);
                d.id = format!("record-{rank}");
                d.node_id = format!("node-{rank}");
                d.conversation_id = format!("topic-{rank}");
                d.partition_id.clear();
                d.status = "active".into();
                d.metadata.remove("message_speakers");
                let when = if rank == 23 {
                    case["recorded"]
                        .as_str()
                        .unwrap_or("2026-02-06T11:30:00+08:00")
                } else if matches!(flag, "now" | "partial") {
                    "2026-03-10T08:00:00+08:00"
                } else {
                    "2026-02-27T12:30:00+08:00"
                };
                d.metadata.insert("message_times".into(), json!({"1":when}));
                if rank == 23 {
                    match flag {
                        "stale" => {
                            d.metadata.remove("source_conversation_revision");
                        }
                        "attributed" => {
                            d.metadata.insert("message_speakers".into(), json!({"1":2}));
                        }
                        "workspace" => d.workspace_id = "other".into(),
                        _ => {}
                    }
                }
                d
            })
            .collect::<Vec<_>>();
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            query: query.into(),
            top_n: 8,
            include_segments: true,
            ..Default::default()
        };
        let opts = EvidenceOptions {
            max_bytes: 832,
            max_estimated_tokens: 208,
            ..Default::default()
        };
        let (text, views) = pack_supplemental_turns(
            &input,
            NaiveDate::from_ymd_opt(2026, 3, 10).unwrap(),
            &snippets,
            &[],
            "",
            &opts,
        );
        let expect_report = case["include"].as_bool().unwrap();
        if other.is_some_and(|t| !text.contains(t))
            || !text.contains(first)
            || text.contains(detail) != expect_report
        {
            failures.push((
                case["case"].clone(),
                text.contains(first),
                text.contains(detail),
                views.len(),
            ));
        }
        assert_eq!(
            text.contains(detail),
            views.iter().any(|v| v.id == "record-23")
        );
        if case["prompt"].is_string() && !expect_report {
            assert!(text.contains(prompt), "{prompt}");
            assert!(views.iter().any(|v| v.content.contains(prompt)), "{prompt}");
        }
        if let Some(request) = keep {
            assert!(text.contains(request), "{request}");
            assert!(views.iter().any(|v| v.id == "record-3"));
        }
        assert!(
            text.len() <= opts.max_bytes
                && estimate_evidence_tokens(&text) <= opts.max_estimated_tokens
        );
    }
    assert!(failures.is_empty(), "{failures:?}");
}
