use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
struct Extra {
    reports: Vec<String>,
    lookups: Vec<String>,
}

#[test]
fn new_amounts_and_dates_are_not_crowded_out_by_restored_lookups() {
    let fixture: Extra = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/inventory_additions.json"
    )))
    .unwrap();
    let input = SearchInput {
        user_id: "u".into(),
        workspace_id: "w".into(),
        include_segments: true,
        top_n: 8,
        query: "How many ornaments do I have?".into(),
        ..Default::default()
    };
    let earlier = Selection::from_positions(vec![0, 5]);
    let allowed = Selection::from_positions(vec![0, 1, 2, 3, 4]);
    let protected = Selection::from_positions(vec![0, 4, 5]);
    let mut observed = 0;
    let mut violations = Vec::new();
    for (kind, report) in fixture.reports.iter().enumerate() {
        let mut text = vec!["I clean my ornaments carefully."];
        text.extend(fixture.lookups.iter().map(String::as_str));
        text.extend([
            report.as_str(),
            "I have fourteen ornaments in the attic.",
            "I paid $125 to clean the floor.",
        ]);
        let docs = text
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let mut d = exchange(x);
                d.metadata.remove("message_speakers");
                d.revision = 2;
                d.node_id = format!("position-{i}");
                d.id = d.node_id.clone();
                d.conversation_id = format!("room-{i}");
                d
            })
            .collect::<Vec<_>>();
        let pool = ExcerptPool::new(
            &input,
            NaiveDate::from_ymd_opt(2026, 6, 10).unwrap(),
            &docs,
            docs.len(),
        );
        for n in (64..=184).step_by(2) {
            let opts = EvidenceOptions {
                max_bytes: n * 4,
                max_estimated_tokens: n,
                ..Default::default()
            };
            let (_, confirm) = pack_turns(&pool, &[], "", &opts, QuotePlan::Retain(&protected));
            if confirm.visible != protected.visible {
                continue;
            }
            let (body, final_view) = pack_turns(
                &pool,
                &[],
                "",
                &opts,
                QuotePlan::WidenInventory {
                    prior: &earlier,
                    allowed: &allowed,
                },
            );
            assert!(body.len() <= 4 * n && estimate_evidence_tokens(&body) <= n);
            assert!(!final_view.contains(6));
            observed += 1;
            if !protected.visible.iter().all(|p| final_view.contains(*p)) {
                violations.push((kind, n));
            }
        }
    }
    assert!(observed > 20);
    assert!(
        violations.is_empty(),
        "{} of {observed} lost a protected detail: {:?}",
        violations.len(),
        violations.first()
    );
}
