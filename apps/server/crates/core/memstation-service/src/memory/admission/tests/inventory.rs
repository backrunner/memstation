use super::{duplicates::segment, *};

#[derive(serde::Deserialize)]
struct Cases {
    forms: Vec<Case>,
    flags: Vec<String>,
}
#[derive(serde::Deserialize)]
struct Case {
    query: String,
    anchor: String,
    extra: String,
    question: String,
    second: String,
    reply: String,
    absent: String,
    hypothesis: String,
    money: String,
    claim: String,
}

fn history(t: &Case, flag: &str) -> Vec<MemoryDocument> {
    let guard = flag == "protected_qualifier";
    let ordinary = if guard && t.query.is_ascii() {
        "Protect the collection and note any discoloration before moving it indoors. ".repeat(16)
    } else {
        t.reply.repeat(16)
    };
    let mut reply = ordinary.clone();
    match flag {
        "date_reply" => reply.push_str(" Remember yesterday."),
        "number_reply" => reply.push_str(" They still own twelve frames."),
        "price_reply" => reply.push_str(" Budget $39."),
        _ => {}
    }
    let request = match flag {
        "protected_qualifier" if !t.query.is_ascii() => "能帮我看看画框的材质吗？",
        "claim" => &t.claim,
        "unconfirmed" => "If I moved these items, would they break?",
        _ => &t.second,
    };
    let extra = match flag {
        "conditional" => &t.hypothesis,
        "money" => &t.money,
        "unrelated" => "I own seven paperweights.",
        _ => &t.extra,
    };
    let anchor = if flag == "absent" {
        &t.absent
    } else {
        &t.anchor
    };
    let longer = format!("{reply} More details.");
    let mut docs = vec![
        segment(0, anchor, "All right.", false),
        segment(1, &t.question, &reply, false),
        segment(2, "I visited the coast last summer.", "Thanks.", false),
        segment(
            3,
            request,
            if flag == "different" { &longer } else { &reply },
            flag == "later",
        ),
        segment(4, extra, "Okay.", false),
    ];
    match flag {
        "bad_role" => {
            docs[3].metadata.remove("assistant_turn_spans");
        }
        "two_replies" => {
            docs[3].metadata.insert("end_sequence".into(), json!(4));
        }
        "no_speaker" => {
            docs[4]
                .metadata
                .insert("message_speakers".into(), json!({"1":1}));
        }
        "anonymous" => docs[4].generation_id.clear(),
        "revision" => docs[4].revision = 0,
        "bad_time" => {
            docs[3]
                .metadata
                .insert("message_times".into(), json!({"1":"invalid"}));
        }
        "bad_user" => {
            docs[4].metadata.remove("user_turn_spans");
        }
        "sourced" => docs[4].conversation_id = docs[0].conversation_id.clone(),
        "previous" => docs[4].generation_id = "earlier".into(),
        "private" => docs[4].partition_id = "closed".into(),
        "wrong_scope" => docs[4].workspace_id = "foreign".into(),
        "other" => docs[4].user_id = "foreign".into(),
        "stale" => docs[4].content.push(' '),
        "speaker" => {
            docs[3]
                .metadata
                .insert("message_speakers".into(), json!({"1":2}));
        }
        "other_partition" => docs[3].partition_id = "other".into(),
        _ => {}
    }
    docs
}

#[test]
fn completing_direct_personal_reports_protects_the_ordinary_transcript() {
    let cases: Cases = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/verified_room.json"
    )))
    .unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();
    let mut bad = vec![];
    for (i, t) in cases.forms.iter().enumerate() {
        for key in &cases.flags {
            let flag = key.as_str();
            let input = SearchInput {
                top_n: 8,
                query: if flag == "secondary" {
                    "What did you tell me about the exhibition?".into()
                } else {
                    t.query.clone()
                },
                ..query()
            };
            let docs = history(t, flag);
            let primary = docs[..4].to_vec();
            let ranked = if flag == "unranked" { 4 } else { 5 };
            for evidence in [true, false] {
                let ctx = Context {
                    pool: ExcerptPool::new(&input, day, &docs, ranked),
                    evidence,
                };
                let text = if evidence {
                    build_evidence_system_prompt(&primary)
                } else {
                    build_injection_system_prompt(&primary)
                };
                let size = estimate_evidence_tokens(&text);
                let mut current = ctx.render(
                    primary.clone(),
                    text.clone(),
                    size,
                    QuotePlan::Expand(&Selection::default()),
                );
                let expected = flag == "repeated";
                ctx.complete_inventory(&mut current, size, None);
                if (current.records.len() == 3) != expected {
                    bad.push((i, flag, evidence));
                    continue;
                }
                if !expected {
                    assert_eq!(current.text, text, "{flag}");
                    continue;
                }
                assert_eq!(current.records, primary[..3]);
                for quote in [&t.anchor, &t.second, &t.question, &t.extra] {
                    assert_eq!(current.text.matches(quote.as_str()).count(), 1);
                }
                assert!(estimate_evidence_tokens(&current.text) <= size);
                assert!(current.text.contains("2026-03-04") && current.text.contains("2026-03-05"));
                let mut expanded = docs.clone();
                ctx.expand(&mut current, &mut expanded, &[], &[], size + 1800);
                assert_eq!(current.records, docs);
                assert_eq!(current.text.matches(t.extra.as_str()).count(), 1);
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[derive(serde::Deserialize)]
struct Copies {
    query: String,
    request: Vec<String>,
    answer: String,
    long: String,
    opening: String,
    extra: String,
    aside: String,
}
#[test]
fn only_repeated_answers_can_make_room_for_an_intact_pair_of_reports() {
    let t: Copies = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/several_copies.json"
    )))
    .unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();
    let input = SearchInput {
        top_n: 8,
        query: t.query.clone(),
        ..query()
    };
    let mut violations = vec![];
    let mut budgets = vec![];
    for n in 2..=6 {
        let reply = t.answer.repeat(5).trim_end().to_owned();
        let extra = format!("{} {}", t.extra, t.long.repeat(n).trim_end());
        let mut docs = t
            .request
            .iter()
            .enumerate()
            .map(|(i, user)| segment(i, user, &reply, false))
            .collect::<Vec<_>>();
        docs.push(segment(6, &t.opening, "Okay.", false));
        docs.push(segment(7, &extra, "Right.", false));
        docs.push(segment(8, &t.aside, "Thanks.", false));
        let primary = docs[..6].to_vec();
        for evidence in [true, false] {
            let ctx = Context {
                pool: ExcerptPool::new(&input, day, &docs, docs.len()),
                evidence,
            };
            let text = if evidence {
                build_evidence_system_prompt(&primary)
            } else {
                build_injection_system_prompt(&primary)
            };
            let size = estimate_evidence_tokens(&text);
            let mut current = ctx.render(
                primary.clone(),
                text,
                size,
                QuotePlan::Expand(&Selection::default()),
            );
            ctx.complete_inventory(&mut current, size, None);
            let count = current.records.len();
            if !(3..6).contains(&count)
                || !current.text.contains(&t.opening)
                || !current.text.contains(&extra)
            {
                violations.push((evidence, n, count));
                continue;
            }
            budgets.push(count);
            assert_eq!(current.records[..3], primary[..3]);
            assert!(estimate_evidence_tokens(&current.text) <= size);
            assert_eq!(current.text.matches(&reply).count(), count);
            for quote in &t.request {
                assert_eq!(current.text.matches(quote).count(), 1);
            }
            for bump in [1, 8, 24, 32, 48, 112, 256, 512, 1536] {
                let mut wider = docs[..8].to_vec();
                ctx.expand(&mut current, &mut wider, &docs[8..], &[], size + bump);
                for quote in t.request.iter().chain([&t.opening, &extra]) {
                    assert_eq!(current.text.matches(quote).count(), 1);
                }
                assert!(estimate_evidence_tokens(&current.text) <= size + bump);
                assert!(
                    !current.text.contains(&t.aside) || current.text.matches(&reply).count() == 6
                );
            }
            assert!(current.records.starts_with(&primary[..3]));
            assert_eq!(current.text.matches(&reply).count(), 6);
        }
    }
    assert!(violations.is_empty(), "{violations:?}");
    assert!(budgets.contains(&4));
}

#[test]
fn confirmed_counts_must_not_evict_ordinary_reports_on_widening() {
    let t: Copies = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/several_copies.json"
    )))
    .unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();
    let input = SearchInput {
        top_n: 8,
        query: t.query.clone(),
        ..query()
    };
    let reply = t.answer.repeat(5);
    let extra = format!("{} {}", t.extra, t.long.repeat(3).trim_end());
    let mut docs = t
        .request
        .iter()
        .enumerate()
        .map(|(i, user)| segment(i, user, &reply, false))
        .collect::<Vec<_>>();
    let primary = docs.clone();
    let reports = [
        "I moved the chairs to the storage unit after work.",
        "I finished painting the chairs and returned the tools.",
        "I carried new chairs out of the house yesterday.",
    ];
    for (i, claim) in reports.into_iter().enumerate() {
        docs.push(segment(i + 6, claim, "Okay.", false));
    }
    for (i, report) in [&t.opening, &extra, &t.aside].into_iter().enumerate() {
        let mut doc = segment(i + 6, report, "Right.", false);
        doc.id = format!("detail-{i}");
        doc.node_id = format!("detail-{i}");
        doc.conversation_id = format!("site-{i}");
        docs.push(doc);
    }
    let mut observed = 0;
    let mut loss = vec![];
    for evidence in [true, false] {
        let ctx = Context {
            pool: ExcerptPool::new(&input, day, &docs, docs.len()),
            evidence,
        };
        let text = if evidence {
            build_evidence_system_prompt(&primary)
        } else {
            build_injection_system_prompt(&primary)
        };
        let size = estimate_evidence_tokens(&text);
        for bump in (8..=480).step_by(8) {
            let run = |complete: bool| {
                let mut next = ctx.render(
                    primary.clone(),
                    text.clone(),
                    size,
                    QuotePlan::Expand(&Selection::default()),
                );
                ctx.complete_reports(&mut next, size);
                ctx.expand(&mut next, &mut primary.clone(), &[], &[], size + bump);
                if complete {
                    ctx.complete_inventory(&mut next, size + bump, None);
                }
                next
            };
            let ordinary = run(false);
            let offered = run(true);
            for report in reports.into_iter().chain([t.aside.as_str()]) {
                if ordinary.text.contains(report) {
                    observed += 1;
                    if !offered.text.contains(report) {
                        loss.push((evidence, bump));
                    }
                }
            }
            assert!(estimate_evidence_tokens(&offered.text) <= size + bump);
        }
    }
    assert!(observed > 100);
    assert!(loss.is_empty(), "{} affected records", loss.len());
}
