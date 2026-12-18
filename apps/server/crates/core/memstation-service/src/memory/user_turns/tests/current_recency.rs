use super::*;
#[test]
fn if_all_expenses_are_current_the_recording_day_cannot_distinguish_them() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        recorded: Option<String>,
        bonus: bool,
        flag: String,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/current_recency.json"
    )))
    .unwrap();
    let mut bad = vec![];
    for (i, c) in cases.into_iter().enumerate() {
        let input = SearchInput {
            query: c.query,
            include_segments: true,
            top_n: 8,
            user_id: "u".into(),
            workspace_id: "w".into(),
            ..Default::default()
        };
        let record = |id: &str, when: Option<&str>| {
            let mut d = exchange("I saved 5 reports and filed 3 photographs.");
            d.id = id.into();
            d.node_id = format!("node:{id}");
            d.conversation_id = id.into();
            d.metadata.remove("message_speakers");
            if let Some(day) = when {
                d.metadata.insert(
                    "message_times".into(),
                    json!({"1":format!("{day}T08:00:00+08:00")}),
                );
            } else {
                d.metadata.remove("message_times");
            }
            d
        };
        let mut docs = [
            record(
                "a",
                Some(if c.flag == "previous" {
                    "2026-04-12"
                } else {
                    "2026-05-12"
                }),
            ),
            record("b", c.recorded.as_deref()),
        ];
        if c.flag == "foreign" {
            docs[1].workspace_id = "foreign".into();
        }
        let day = NaiveDate::from_ymd_opt(2026, 5, 14).unwrap();
        let pool = ExcerptPool::new(&input, day, &docs, docs.len());
        let index = Index::new(&pool);
        let turns = collect_turns(&index, &[], 2048, &Selection::default(), false);
        let actual = matches!(
            turns[0].signals.report,
            Report::Detailed { period: Some(_) }
        );
        let expected = c.bonus;
        if actual != expected || !index.dates.in_period(turns[0].time) {
            bad.push((i, c.flag, actual, expected));
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
