//! Decoder regressions. The mock reader sees no labels. Real provider scores
//! require a separate, preregistered paired run.
use memstation_service::memory::events::{EventReader, VisibleTurn};
use serde_json::{Value, json};

const SUM: &str = "How much did I pay?";
const COUNT: &str = "How many trips did I take?";

fn fixture(lines: &[&str], reverse: bool) -> (String, Vec<VisibleTurn>) {
    let mut context = String::new();
    let mut sources = Vec::new();
    let mut order = lines.iter().enumerate().collect::<Vec<_>>();
    if reverse {
        order.reverse();
    }
    for (i, text) in order {
        let id = format!("C{}", i + 1);
        context.push_str(&format!("[{id}]\nuser: "));
        let start = context.len();
        context.push_str(text);
        sources.push(
            serde_json::from_value(json!({
                "source":id,"position":1,"role":"user","start":start,"end":context.len(),
                "at":format!("2026-03-{}T12:00:00+08:00",10+i)
            }))
            .unwrap(),
        );
        context.push_str("\nassistant: Try paying 999.\n");
    }
    (context, sources)
}

fn check(q: &str, lines: &[&str], data: &Value, reverse: bool) -> Result<Value, String> {
    let (ctx, turns) = fixture(lines, reverse);
    let parsed =
        EventReader::new(q, clock(), &ctx, &turns).and_then(|r| r.resolve(&data.to_string()));
    parsed
        .map(|report| json!(report))
        .map_err(|e| e.to_string())
}

fn entry(i: usize, text: &str, state: &str, qty: Option<&str>) -> Value {
    json!({"who":"speaker","what":"activity","when":"?","state":state,"qty":qty,
        "source":format!("C{i}"),"quote":text})
}

fn support(i: usize, text: &str, relation: &str) -> Value {
    json!({"source":format!("C{i}"),"quote":text,"relation":relation})
}

fn reply(events: Vec<Value>) -> Value {
    json!({"unit":"USD","events":events,"note":""})
}

#[test]
fn paired_decisions_compute_both_readings_in_either_order() {
    let histories: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_boundaries.json"
    ))
    .unwrap();
    let checks: Vec<[Value; 2]> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_decisions.json"
    ))
    .unwrap();
    // The numbers come from manually annotated, synthetic reader responses.
    let quantities = [
        ("18", "40"),
        ("1", "1"),
        ("37", "37"),
        ("4", "2"),
        ("2", "3"),
        ("2", "1"),
        ("86", "12"),
        ("3", "2"),
    ];
    assert_eq!(histories.len(), checks.len());
    assert_eq!(checks.len(), quantities.len());
    for ((pair, expected), (a, b)) in histories.iter().zip(checks).zip(quantities) {
        let question = pair["query"].as_str().unwrap();
        let first = pair["first"].as_str().unwrap();
        for (side, case) in expected.iter().enumerate() {
            let second = pair["alternatives"][side].as_str().unwrap();
            let mut old = entry(1, first, "add", Some(a));
            let mut current = entry(2, second, "add", Some(b));
            if !first.contains(a) {
                old["implicit"] = json!(true);
            }
            if !second.contains(b) {
                current["implicit"] = json!(true);
            }
            let events = match case["link"].as_str() {
                Some("same") => {
                    old["links"] = json!([support(2, second, "same")]);
                    vec![old]
                }
                Some("replaces") => {
                    current["links"] = json!([support(1, first, "replaces")]);
                    vec![current]
                }
                _ => {
                    let state = case["state"].as_str().unwrap();
                    current["state"] = json!(state);
                    if !matches!(state, "add" | "refund" | "maybe") {
                        current["qty"] = Value::Null;
                        current["implicit"] = json!(false);
                    }
                    vec![old, current]
                }
            };
            let mut response = reply(events);
            response["unit"] = json!("units");
            if !case["inclusive"].is_null() {
                response["events"][1]["condition"] = json!("If the report is accurate");
            }
            for reverse in [false, true] {
                let out = check(question, &[first, second], &response, reverse).unwrap();
                assert_eq!(out["totals"][0]["total"], case["total"]);
                let alternatives = out["totals"][0]["alternatives"].as_array().unwrap();
                assert_eq!(
                    alternatives.len(),
                    usize::from(!case["inclusive"].is_null())
                );
                if let Some(option) = alternatives.first() {
                    assert_eq!(option["amount"], case["inclusive"]);
                }
                assert!(
                    out["answer"]
                        .as_str()
                        .unwrap()
                        .starts_with(case["total"].as_str().unwrap())
                );
                if let Some(link) = case["link"].as_str() {
                    assert_eq!(out["events"][0]["links"][0]["relation"], link);
                } else {
                    assert_eq!(out["events"][1]["state"], case["state"]);
                }
            }
        }
    }
}

#[test]
fn citations_are_unique_visible_non_overlapping_utf8_spans() {
    let lines = ["我付了 18.35 元。另付 2 元。", "I got 0.35 back."];
    let first = entry(1, "我付了 18.35 元", "add", Some("18.35"));
    let second = entry(1, "另付 2 元", "add", Some("2"));
    let last = entry(2, "0.35 back", "refund", Some("0.35"));
    let data = reply(vec![first.clone(), second, last]);
    let out = check(SUM, &lines, &data, false).unwrap();
    assert_eq!(out["answer"], "20 USD");
    let src = &out["events"][0]["source"];
    let (ctx, turns) = fixture(&lines, false);
    assert_eq!(
        &ctx[src["start"].as_u64().unwrap() as usize..src["end"].as_u64().unwrap() as usize],
        "我付了 18.35 元"
    );
    assert_eq!(src["position"], 1);
    assert_eq!(src["at"], "2026-03-10T12:00:00+08:00");
    for bad in [
        json!(["C0", "18.35"]),
        json!(["C1", "Try paying 999."]),
        json!(["C2", "我付了"]),
        json!(["C1", "18.35元"]),
        json!(["C1", ""]),
        json!(["C1", "元。"]),
    ] {
        let mut copy = data.clone();
        copy["events"][0]["source"] = bad[0].clone();
        copy["events"][0]["quote"] = bad[1].clone();
        assert!(check(SUM, &lines, &copy, false).is_err());
    }
    let overlap = entry(1, "付了 18.35", "add", Some("18.35"));
    for item in [first.clone(), overlap] {
        assert!(check(SUM, &lines, &reply(vec![first.clone(), item]), false).is_err());
    }
    let mut duplicate = data.clone();
    duplicate["events"][0]["links"] = json!([support(2, lines[1], "same")]);
    assert!(check(SUM, &lines, &duplicate, false).is_err());
    for (key, bad) in [
        ("source", json!("private-key")),
        ("source", json!("C01")),
        ("start", json!(turns[0].start + 1)),
        ("end", json!(ctx.len() + 1)),
        ("position", json!(0)),
    ] {
        let mut altered = json!(turns);
        altered[0][key] = bad;
        let altered: Vec<VisibleTurn> = serde_json::from_value(altered).unwrap();
        assert!(EventReader::new(SUM, clock(), &ctx, &altered).is_err());
    }
    let mut altered = json!(turns);
    altered[0]["role"] = json!("assistant");
    assert!(serde_json::from_value::<Vec<VisibleTurn>>(altered).is_err());
    let mut dup = turns.clone();
    dup.push(turns[0].clone());
    assert!(EventReader::new(SUM, clock(), &ctx, &dup).is_err());
}

#[test]
fn amounts_are_exact_bounded_and_corrections_have_direction() {
    let lines = ["I paid 19.10.", "Actually it cost 0.20."];
    let mut item = entry(2, lines[1], "add", Some("0.2"));
    item["links"] = json!([support(1, lines[0], "replaces")]);
    assert_eq!(
        check(SUM, &lines, &reply(vec![item.clone()]), false).unwrap()["answer"],
        "0.2 USD"
    );
    item["source"] = json!("C1");
    item["quote"] = json!(lines[0]);
    item["qty"] = json!("19.10");
    item["links"] = json!([support(2, lines[1], "replaces")]);
    assert!(check(SUM, &lines, &reply(vec![item]), false).is_err());
    for invalid in [
        "1",
        "9.1",
        "10",
        "9",
        "-19.1",
        "019.10",
        " +19.10",
        "1e2",
        "NaN",
        ".5",
        "0.0000001",
        "9999999999999999999",
    ] {
        let data = reply(vec![entry(1, lines[0], "add", Some(invalid))]);
        assert!(check(SUM, &lines, &data, false).is_err(), "{invalid}");
    }
    let data = reply(vec![
        entry(1, lines[0], "add", Some("19.10")),
        entry(2, lines[1], "add", Some("0.20")),
    ]);
    assert_eq!(
        check(SUM, &lines, &data, false).unwrap()["answer"],
        "19.3 USD"
    );
    assert!(check(COUNT, &lines, &data, false).is_err());
    let mut bad = data.clone();
    bad["events"][0]["untrusted"] = json!(1);
    assert!(check(SUM, &lines, &bad, false).is_err());
    for key in ["answer", "condition", "result"] {
        let mut bad = data.clone();
        bad[key] = json!("19.3 USD");
        assert!(check(SUM, &lines, &bad, false).is_err());
    }
}

#[test]
fn incomplete_and_uncertain_results_cannot_silently_become_precise() {
    let lines = ["Paid 15.", "Refund might be 3."];
    let data = reply(vec![
        entry(1, lines[0], "add", Some("15")),
        entry(2, lines[1], "maybe_refund", Some("3")),
    ]);
    assert!(check(SUM, &lines, &data, false).is_err());
    let mut data = data;
    data["events"][1]["condition"] = json!("If refunded");
    let out = check(SUM, &lines, &data, false).unwrap();
    assert_eq!(out["answer"], "15 USD\nIf refunded 12 USD");
    let mut unknown = reply(vec![entry(2, lines[1], "unknown", None)]);
    assert!(check(SUM, &lines, &unknown, false).is_err());
    unknown["note"] = json!("No confirmed amount.");
    assert_eq!(
        check(SUM, &lines, &unknown, false).unwrap()["totals"],
        json!([])
    );
    let zero = reply(vec![entry(1, "Paid 0", "add", Some("0"))]);
    assert_eq!(
        check(SUM, &["Paid 0"], &zero, false).unwrap()["answer"],
        "0 USD"
    );
    for query in [
        "How much do I have now?",
        "What should I buy?",
        "How many days since the trip?",
    ] {
        assert!(check(query, &lines, &data, false).is_err());
    }
}

#[test]
fn a_single_unquantified_occurrence_cannot_support_an_arbitrary_count() {
    let lines = ["I visited the ridge."];
    let mut data = reply(vec![entry(1, lines[0], "add", Some("1"))]);
    data["unit"] = json!("trips");
    let out = check(COUNT, &lines, &data, false).unwrap();
    assert_eq!(out["events"][0]["basis"], "occurrence");
    for value in ["0", "2", "100", "999999999999999999"] {
        data["events"][0]["qty"] = json!(value);
        assert!(check(COUNT, &lines, &data, false).is_err());
    }
    let lines = [
        "Two trips took me to the ridge.",
        "I visited the lake and the coast separately.",
    ];
    let mut data = reply(vec![
        entry(1, lines[0], "add", Some("2")),
        entry(2, lines[1], "add", Some("2")),
    ]);
    data["unit"] = json!("trips");
    assert!(check(COUNT, &lines, &data, false).is_err());
    data["events"][1]["implicit"] = json!(true);
    let out = check(COUNT, &lines, &data, true).unwrap();
    assert_eq!(out["events"][0]["basis"], "number_word");
    assert_eq!(out["events"][1]["basis"], "interpreted");
    assert_eq!(out["answer"], "4 trips");
}

#[test]
fn declared_inferences_are_never_upgraded_by_incidental_numbers() {
    let line = "On the 2nd I visited the coast and the lake separately.";
    let mut data = reply(vec![entry(1, line, "add", Some("2"))]);
    data["events"][0]["implicit"] = json!(true);
    let out = check(COUNT, &[line], &data, false).unwrap();
    assert_eq!(out["events"][0]["basis"], "interpreted");
    assert_eq!(out["events"][0]["literal"], false);
}

#[test]
fn comparisons_keep_separate_group_totals_and_ties() {
    let lines = ["I paid 7 to one firm.", "7 to another one."];
    let mut data = reply(vec![
        entry(1, lines[0], "add", Some("7")),
        entry(2, lines[1], "add", Some("7")),
    ]);
    let q = "Where did I spend the most money?";
    assert!(check(q, &lines, &data, false).is_err());
    data["events"][0]["group"] = json!("a");
    data["events"][1]["group"] = json!("b");
    let report = check(q, &lines, &data, false).unwrap();
    assert_eq!(report["answer"], "a 7 USD\nb 7 USD");
    assert_eq!(report["comparison"]["highest"], json!(["a", "b"]));
    assert_eq!(report["comparison"]["lowest"], json!(["a", "b"]));
    data["events"][1]["state"] = json!("estimate");
    assert!(check(q, &lines, &data, false).unwrap()["comparison"].is_null());
    assert!(check(SUM, &lines, &data, false).is_err());
}

#[test]
fn changing_a_calculation_requires_a_concrete_selection_of_conditions() {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_counterexamples.json"
    ))
    .unwrap();
    for case in cases {
        let query = match case["operation"].as_str().unwrap() {
            "sum" => SUM,
            "count" => COUNT,
            "compare" => "Where did I spend the most money?",
            _ => panic!("unexpected operation"),
        };
        let rows = case["events"].as_array().unwrap();
        let lines = rows
            .iter()
            .map(|row| row[0].as_str().unwrap())
            .collect::<Vec<_>>();
        let events = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut event = entry(i + 1, lines[i], row[1].as_str().unwrap(), row[2].as_str());
                event["group"] = row[3].clone();
                if let Some(condition) = row.get(4) {
                    event["condition"] = condition.clone();
                }
                event
            })
            .collect();
        let mut data = reply(events);
        data["unit"] = json!("units");
        data["note"] = json!("Review uncertain entries.");
        for reverse in [false, true] {
            let out = check(query, &lines, &data, reverse).unwrap();
            assert_eq!(out.get("counterexamples"), Some(&case["changes"]), "{case}");
            assert_eq!(out["note"], data["note"]);
            assert!(
                out["answer"]
                    .as_str()
                    .unwrap()
                    .ends_with("Review uncertain entries.")
            );
            data["events"].as_array_mut().unwrap().reverse();
        }
    }
}

#[test]
fn conditional_totals_combine_shared_changes_before_bounding_the_result() {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_ranges.json"
    ))
    .unwrap();
    for case in cases {
        let query = match case["operation"].as_str() {
            Some("count") => COUNT,
            Some("sum") => SUM,
            _ => panic!("unsupported calculation in {case}"),
        };
        let rows = case["events"].as_array().unwrap();
        let lines = rows
            .iter()
            .map(|r| r[0].as_str().unwrap())
            .collect::<Vec<_>>();
        let events = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut event = entry(i + 1, lines[i], row[1].as_str().unwrap(), row[2].as_str());
                if let Some(condition) = row.get(3) {
                    event["condition"] = condition.clone();
                }
                event
            })
            .collect();
        let mut data = reply(events);
        data["unit"] = json!("units");
        data["note"] = json!("Check the terms.");
        for reverse in [false, true] {
            let report = check(query, &lines, &data, reverse).unwrap();
            let total = &report["totals"][0];
            assert_eq!(
                total.get("conditional_range"),
                Some(&case["range"]),
                "{case}"
            );
            data["events"].as_array_mut().unwrap().reverse();
        }
    }
}

#[test]
fn conditional_comparisons_only_certify_invariant_extremes() {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_comparisons.json"
    ))
    .unwrap();
    for case in cases {
        let rows = case["events"].as_array().unwrap();
        let reports = rows
            .iter()
            .map(|row| {
                format!(
                    "My {} entry for {} is {}.",
                    row[1].as_str().unwrap(),
                    row[0].as_str().unwrap(),
                    row[2].as_str().unwrap_or("unresolved")
                )
            })
            .collect::<Vec<_>>();
        let lines = reports.iter().map(String::as_str).collect::<Vec<_>>();
        let events = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut event = entry(i + 1, lines[i], row[1].as_str().unwrap(), row[2].as_str());
                event["group"] = row[0].clone();
                if let Some(condition) = row.get(3) {
                    event["condition"] = condition.clone();
                }
                event
            })
            .collect();
        let mut data = reply(events);
        data["note"] = json!("Check the pending entries.");
        let query = "Where did I spend the most money?";
        for reverse in [false, true] {
            let report = check(query, &lines, &data, reverse).unwrap();
            assert_eq!(report["comparison"], case["comparison"], "{case}");
            assert_eq!(report["events"].as_array().unwrap().len(), rows.len());
            if rows.iter().any(|row| row.get(3).is_some()) {
                assert!(report["answer"].as_str().unwrap().contains("If "));
            }
            data["events"].as_array_mut().unwrap().reverse();
        }
    }
}

fn clock() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 3, 16).unwrap()
}

#[test]
fn calendar_eligibility_uses_reported_event_precision() {
    let q = "How many deliveries did I get last month?";
    let lines = ["I got one in February.", "Another arrived on March 1."];
    let mut data = reply(vec![
        entry(1, lines[0], "add", Some("1")),
        entry(2, lines[1], "outside", None),
    ]);
    data["events"][0]["when"] = json!("2026-02");
    data["events"][1]["when"] = json!("2026-03-01");
    let result = check(q, &lines, &data, false).unwrap();
    assert_eq!(result["events"][0]["placement"], "within");
    assert_eq!(result["events"][1]["placement"], "outside");
    assert_eq!(result["window"]["end"], "2026-02-28");
    for invalid in [
        "2026-02-29",
        "2026-2",
        "2026-02-02..2026-02-01",
        "2026-01-31",
        "2026",
        "2026-02-01..2026-03-01",
        "2026-12",
        "0000",
        "0000-01-01",
    ] {
        data["events"][0]["when"] = json!(invalid);
        assert!(check(q, &lines, &data, false).is_err(), "{invalid}");
    }
    data["events"][0]["when"] = json!("2026-02-01..2026-02-28");
    let rolling = "How many deliveries did I get in the past month?";
    assert!(check(rolling, &lines, &data, false).is_err());
    data["events"][0]["state"] = json!("maybe");
    data["events"][1]["state"] = json!("add");
    data["events"][1]["qty"] = json!("1");
    data["events"][0]["condition"] = json!("Depending on day");
    data["unit"] = json!("deliveries");
    let out = check(rolling, &lines, &data, true).unwrap();
    assert_eq!(out["window"]["kind"], "rolling");
    assert_eq!(out["events"][0]["placement"], "overlap");
    assert_eq!(out["answer"], "1 deliveries\nDepending on day 2 deliveries");
}

#[test]
fn a_quote_cannot_split_a_numeric_token_to_validate_an_amount() {
    let lines = ["I received $1,250.50 in fees."];
    for (snippet, value) in [
        ("received $1", "1"),
        ("250.50", "250.5"),
        ("250", "250"),
        ("50 in fees", "50"),
        ("1,250", "1250"),
    ] {
        assert!(
            check(
                SUM,
                &lines,
                &reply(vec![entry(1, snippet, "add", Some(value))]),
                false
            )
            .is_err(),
            "{snippet}"
        );
    }
    let complete = reply(vec![entry(1, "$1,250.50", "add", Some("1250.50"))]);
    assert_eq!(
        check(SUM, &lines, &complete, false).unwrap()["events"][0]["literal"],
        true
    );
}

#[test]
fn amounts_at_the_end_of_a_long_turn_must_be_complete_tokens() {
    let prefix = "A different payment of 3. ".repeat(16_000);
    let message =
        format!("{prefix}🍵三十二元、twenty-three dollars and $1,250.50 for a five-day pass.");
    for (quote, qty) in [
        ("十二元", "12"),
        ("三十", "30"),
        ("three dollars", "3"),
        ("five", "5"),
        ("$1", "1"),
        ("250.50", "250.50"),
        ("50 for", "50"),
    ] {
        let data = reply(vec![entry(1, quote, "add", Some(qty))]);
        assert!(check(SUM, &[&message], &data, false).is_err(), "{quote}");
    }
    for (quote, qty) in [("三十二", "32"), ("1,250.50", "1250.50")] {
        let data = reply(vec![entry(1, quote, "add", Some(qty))]);
        assert!(check(SUM, &[&message], &data, false).is_ok(), "{quote}");
    }
}

#[test]
fn extra_histories_and_their_separate_keys_are_well_formed() {
    let histories: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_eligibility.json"
    ))
    .unwrap();
    let keys: Vec<[Value; 2]> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_eligibility_checks.json"
    ))
    .unwrap();
    assert_eq!(histories.len(), keys.len());
    assert!(!keys.is_empty());
    for (pair, key) in histories.iter().zip(keys) {
        let question = pair["query"].as_str().unwrap();
        let sides = pair["alternatives"].as_array().unwrap();
        assert_eq!(sides.len(), 2);
        assert_ne!(sides[0], sides[1]);
        assert_ne!(key[0], key[1]);
        for (alternative, labels) in sides.iter().zip(key) {
            assert!(labels["total"].is_string());
            assert_ne!(labels["state"].is_string(), labels["link"].is_string());
            let (context, turns) = fixture(
                &[
                    pair["first"].as_str().unwrap(),
                    alternative.as_str().unwrap(),
                ],
                false,
            );
            assert!(
                EventReader::new(question, clock(), &context, &turns)
                    .unwrap()
                    .operation()
                    .is_some()
            );
        }
    }
}

#[test]
fn an_event_has_exactly_one_current_report_regardless_of_order() {
    let lines = ["I paid 24.", "The charge was 30.", "Actually, 35."];
    let first = support(1, lines[0], "replaces");
    let second = support(2, lines[1], "replaces");
    let mut latest = entry(3, lines[2], "add", Some("35"));
    for seq in [
        vec![first.clone(), second.clone()],
        vec![second.clone(), first.clone()],
    ] {
        latest["links"] = json!(seq);
        let out = check(SUM, &lines, &reply(vec![latest.clone()]), true).unwrap();
        assert_eq!(out["answer"], "35 USD");
        assert_eq!(out["events"].as_array().unwrap().len(), 1);
        assert_eq!(out["events"][0]["links"].as_array().unwrap().len(), 2);
    }
    assert!(check(SUM, &lines, &reply(vec![first.clone()]), false).is_err());
    let duplicate = entry(2, lines[1], "add", Some("30"));
    assert!(check(SUM, &lines, &reply(vec![duplicate, latest.clone()]), false).is_err());
    for (field, value) in [
        ("qty", json!("24")),
        ("relation", json!("prior")),
        ("relation", json!("add")),
        ("state", json!("add")),
        ("links", json!([first.clone()])),
        ("when", json!("2026-02-30")),
    ] {
        let mut bad = latest.clone();
        bad["links"][0][field] = value;
        assert!(check(SUM, &lines, &reply(vec![bad]), false).is_err());
    }
    let mut old_format = latest.clone();
    old_format["id"] = json!("a");
    assert!(check(SUM, &lines, &reply(vec![old_format]), false).is_err());
    let (ctx, mut turns) = fixture(&lines, false);
    turns[0].at = None;
    let request = reply(vec![latest]);
    assert!(
        EventReader::new(SUM, clock(), &ctx, &turns)
            .unwrap()
            .resolve(&request.to_string())
            .is_err()
    );
}

#[test]
fn standalone_context_has_no_operand_and_support_cannot_float() {
    let lines = [
        "I chose a notebook.",
        "I paid 18.",
        "I picked up that notebook.",
    ];
    let context = entry(1, lines[0], "context", None);
    assert!(check(SUM, &lines, &reply(vec![context.clone()]), false).is_err());
    let mut item = entry(2, lines[1], "add", Some("18"));
    let mut linked = support(3, lines[2], "context");
    linked["when"] = json!("2026-03");
    item["links"] = json!([linked.clone()]);
    let data = reply(vec![context, item]);
    let out = check(SUM, &lines, &data, true).unwrap();
    assert_eq!(out["answer"], "18 USD");
    assert_eq!(out["events"][1]["links"][0]["when"], "2026-03");
    assert!(out["events"][1]["links"][0]["who"].is_null());
    let mut bad = data.clone();
    bad["events"][0]["qty"] = json!("1");
    assert!(check(SUM, &lines, &bad, false).is_err());
    bad = data.clone();
    bad["events"][1]["links"] = json!(vec![linked; 63]);
    assert!(
        check(SUM, &lines, &bad, false)
            .unwrap_err()
            .contains("limits")
    );
    bad = data;
    bad["events"][0]["state"] = json!("same");
    assert!(check(SUM, &lines, &bad, false).is_err());
}

#[test]
fn word_amounts_are_audited_separately_from_digit_matches() {
    let data = reply(vec![entry(1, "three hours", "add", Some("3"))]);
    let out = check(SUM, &["three hours"], &data, false).unwrap();
    assert_eq!(out["events"][0]["basis"], "number_word");
    assert_eq!(out["events"][0]["literal"], false);
    assert!(check(SUM, &["twentythree hours"], &data, false).is_err());
    let wrong = reply(vec![entry(1, "three hours", "add", Some("13"))]);
    assert!(check(SUM, &["three hours"], &wrong, false).is_err());
    let zh = reply(vec![entry(1, "十二小时", "add", Some("12"))]);
    assert_eq!(
        check(SUM, &["十二小时"], &zh, false).unwrap()["events"][0]["basis"],
        "number_word"
    );
    assert!(check(SUM, &["三十二小时"], &zh, false).is_err());
}

#[test]
fn distinct_conditions_are_never_combined_without_an_explicit_joint_reading() {
    let lines = [
        "I paid 20.",
        "The train may have cost 16.",
        "There might also be a 3 refund.",
        "Possibly 2 in fees.",
    ];
    let mut data = reply(vec![
        entry(1, lines[0], "add", Some("20")),
        entry(2, lines[1], "maybe", Some("16")),
        entry(3, lines[2], "maybe_refund", Some("3")),
        entry(4, lines[3], "maybe", Some("2")),
    ]);
    for (i, prefix) in [(1, "If rail"), (2, "If bus"), (3, "If rail")] {
        data["events"][i]["condition"] = json!(prefix);
    }
    let report = check(SUM, &lines, &data, true).unwrap();
    assert_eq!(report["totals"][0]["total"], "20");
    assert_eq!(
        report["totals"][0]["alternatives"],
        json!([
            {"condition":"If bus","amount":"17"},{"condition":"If rail","amount":"38"}
        ])
    );
    assert_eq!(report["answer"], "20 USD\nIf bus 17 USD\nIf rail 38 USD");
    data["events"][0]["condition"] = json!("not eligible");
    assert!(check(SUM, &lines, &data, false).is_err());
    data["events"][0]["condition"] = Value::Null;
    data["events"][1]["condition"] = json!("  ");
    assert!(check(SUM, &lines, &data, false).is_err());
}

#[test]
fn optional_position_disambiguates_a_quote_without_changing_the_speaker() {
    let text = "I paid 12.";
    let (ctx, mut turns) = fixture(&[text, text], false);
    let ctx = ctx.replace("[C2]", "[C1]");
    turns[1].source = "C1".into();
    turns[1].position = 3;
    let reader = EventReader::new(SUM, clock(), &ctx, &turns).unwrap();
    let mut data = reply(vec![entry(1, text, "add", Some("12"))]);
    assert!(reader.resolve(&data.to_string()).is_err());
    for invalid in [0, 2, 4] {
        data["events"][0]["position"] = json!(invalid);
        assert!(reader.resolve(&data.to_string()).is_err());
    }
    data["events"][0]["position"] = json!(3);
    let report = reader.resolve(&data.to_string()).unwrap();
    assert_eq!(report.events[0].source.start, turns[1].start);
    let (ctx, mut turns) = fixture(&[text], false);
    let ctx = ctx.replace("user: ", "assistant: user: ");
    turns[0].start += 11;
    turns[0].end += 11;
    assert!(EventReader::new(SUM, clock(), &ctx, &turns).is_err());
}

#[test]
fn exact_source_quantity_conversions_preserve_the_original_measurement() {
    let q = "How many hours did I spend at the shop?";
    let lines = [
        "I spent 1.25 h at the shop.",
        "I spent another 45 minutes there.",
    ];
    let mut data = reply(vec![
        entry(1, lines[0], "add", Some("1.25")),
        entry(2, lines[1], "add", Some("45")),
    ]);
    data["unit"] = json!("h");
    data["events"][1]["from_unit"] = json!("min");
    let result = check(q, &lines, &data, true).unwrap();
    assert_eq!(result["totals"][0]["total"], "2");
    assert_eq!(result["events"][1]["qty"], "0.75");
    assert_eq!(
        result["events"][1]["conversion"],
        json!({"qty":"45","unit":"min"})
    );
    for invalid in ["USD", "m", "kg", "hours", "", "h"] {
        data["events"][1]["from_unit"] = json!(invalid);
        assert!(check(q, &lines, &data, false).is_err());
    }
    data["events"][1]["from_unit"] = json!("min");
    data["events"][1]["qty"] = json!("0.75");
    assert!(check(q, &lines, &data, false).is_err());
    data["events"][1]["implicit"] = json!(true);
    assert!(check(q, &lines, &data, false).is_err());
    for (raw, from, to, ok) in [
        ("1", "min", "h", None),
        ("15", "s", "min", Some("0.25")),
        ("3", "kg", "g", Some("3000")),
        ("700", "mL", "L", Some("0.7")),
        ("1.01", "km", "cm", Some("101000")),
        ("2", "USD", "EUR", None),
    ] {
        let mut d = reply(vec![entry(1, raw, "add", Some(raw))]);
        d["unit"] = json!(to);
        d["events"][0]["from_unit"] = json!(from);
        let r = check(SUM, &[raw], &d, false);
        assert_eq!(r.is_ok(), ok.is_some());
        if let Some(v) = ok {
            assert_eq!(r.unwrap()["totals"][0]["total"], v);
        }
        assert!(check(COUNT, &[raw], &d, false).is_err());
    }
}
