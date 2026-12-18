use super::*;

#[test]
fn a_possible_price_without_a_subject_does_not_get_the_numeric_bonus() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        body: String,
        plain: bool,
        #[serde(default)]
        change: String,
    }
    let data: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/proposed_amounts.json"
    )))
    .unwrap();
    let mut bad = vec![];
    for (i, c) in data.into_iter().enumerate() {
        let mut one = exchange(&c.body);
        one.metadata.remove("message_speakers");
        let mut docs = Vec::new();
        match c.change.as_str() {
            "" => (),
            "speaker" => {
                one.metadata
                    .insert("message_speakers".into(), json!({"1":4}));
            }
            "past" => {
                one.metadata
                    .insert("message_times".into(), json!({"1":"2026-04-03T15:00:00Z"}));
            }
            "undated" => {
                one.metadata.remove("message_times");
            }
            "linked" => {
                let mut two = exchange("I ordered garden plants for $7. 我买了鲜花。");
                two.metadata.remove("message_speakers");
                two.id = "second".into();
                two.node_id = "second".into();
                two.metadata.insert("start_sequence".into(), json!(3));
                two.metadata.insert("end_sequence".into(), json!(4));
                two.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(3);
                two.metadata
                    .insert("message_times".into(), json!({"3":"2026-05-04T08:00:00Z"}));
                docs.push(two);
            }
            "earlier" => {
                let mut another = exchange("I paid $40 for stationery. 我买了文具。");
                another.id = "other".into();
                another.node_id = "other".into();
                another.conversation_id = "other".into();
                another.metadata.remove("message_speakers");
                another
                    .metadata
                    .insert("message_times".into(), json!({"1":"2026-02-01T05:00:00Z"}));
                docs.push(another);
            }
            unknown => panic!("{unknown}"),
        }
        docs.insert(0, one);
        let req = SearchInput {
            query: c.query,
            include_segments: true,
            user_id: "u".into(),
            workspace_id: "w".into(),
            top_n: 8,
            ..Default::default()
        };
        let pool = ExcerptPool::new(
            &req,
            NaiveDate::from_ymd_opt(2026, 5, 16).unwrap(),
            &docs,
            docs.len(),
        );
        let index = Index::new(&pool);
        let turns = collect_turns(&index, &[], 4096, &Selection::default(), false);
        let prior = Report::parse(&format!("user: {}", c.body), false);
        let changed = &turns[0].signals.report;
        let actual = matches!(prior, Report::Detailed { .. }) && matches!(changed, Report::Plain);
        assert_eq!(
            matches!(prior, Report::Absent),
            matches!(changed, Report::Absent)
        );
        if c.plain != actual {
            bad.push((i, actual));
        }
        let (_, selection) = pack_turns(
            &pool,
            &[],
            "",
            &EvidenceOptions::default(),
            QuotePlan::Expand(&Selection::default()),
        );
        assert!(selection.contains(0));
    }
    assert!(bad.is_empty(), "{bad:?}");
}
