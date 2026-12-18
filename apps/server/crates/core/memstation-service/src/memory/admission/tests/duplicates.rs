use super::*;

#[derive(serde::Deserialize)]
struct Fixture {
    forms: Vec<Text>,
    flags: Vec<String>,
}

#[derive(serde::Deserialize)]
struct Text {
    query: String,
    anchor: String,
    extra: String,
    reply: String,
    hypothesis: String,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/repeated_replies.json"
    )))
    .unwrap()
}

pub(super) fn segment(id: usize, user: &str, reply: &str, follow: bool) -> MemoryDocument {
    let mut doc = exchange(1);
    doc.revision = 2;
    doc.generation_id = "import".into();
    doc.partition_id = "common".into();
    doc.node_id = format!("node-{id}");
    doc.id = format!("record-{id}");
    doc.conversation_id = format!("thread-{id}");
    let start = format!("user: {user}");
    let body = format!("{start}\nassistant: {reply}");
    doc.metadata.insert(
        "assistant_turn_spans".into(),
        json!([{"sequence":2,"start":start.len()+1,"end":body.len()}]),
    );
    let mut spans = vec![json!({"sequence":1,"start":0,"end":start.len()})];
    doc.content = if follow {
        let tail = format!("{body}\nuser: Please keep a copy for the office.");
        doc.metadata.insert("end_sequence".into(), json!(3));
        spans.push(json!({"sequence":3,"start":body.len()+1,"end":tail.len()}));
        tail
    } else {
        body
    };
    doc.metadata.insert("user_turn_spans".into(), json!(spans));
    doc.metadata.insert(
        "content_hash".into(),
        json!(hex::encode(Sha256::digest(&doc.content))),
    );
    doc.metadata
        .insert("source_conversation_revision".into(), json!(3));
    let time = format!("2026-03-0{}T08:00:00+08:00", id + 1);
    doc.metadata
        .insert("message_times".into(), json!({"1":time,"2":time,"3":time}));
    doc
}

fn dossier(f: &Text, flag: &str) -> Vec<MemoryDocument> {
    let reply = match flag {
        "answer_count" => format!("You have two courses remaining. {}", f.reply.repeat(32)),
        "answer_count_zh" => format!("还剩三次。{}", f.reply.repeat(32)),
        "reply_price" => format!("The fee was $40. {}", f.reply.repeat(32)),
        "reply_date" => format!("The event happened yesterday. {}", f.reply.repeat(32)),
        "short" => "Ok.".into(),
        _ => f.reply.repeat(32),
    };
    let extra = match flag {
        "small_claim" => "I started a course.".into(),
        "hypothetical" => f.hypothesis.clone(),
        "quote" => format!("She wrote: “{}”", f.extra),
        "no_link" => "I made a new timetable yesterday.".into(),
        "reported_elsewhere" => f.anchor.clone(),
        "unrelated" => "Can you check whether the climbing exam is open?".into(),
        _ => f.extra.clone(),
    };
    let mut docs = vec![
        segment(0, &f.anchor, &reply, flag == "extra_turn"),
        segment(1, &f.anchor, &reply, flag == "extra_turn"),
        segment(2, &extra, "Noted.", false),
    ];
    match flag {
        "multiple_replies" => {
            for (n, doc) in docs.iter_mut().take(2).enumerate() {
                *doc = segment(n, &f.anchor, &reply, true);
                let start = doc.content.len() + 1;
                doc.content.push_str("\nassistant: Another note.");
                let mut spans = doc.metadata["assistant_turn_spans"]
                    .as_array()
                    .unwrap()
                    .clone();
                spans.push(json!({"sequence":4,"start":start,"end":doc.content.len()}));
                doc.metadata.insert("end_sequence".into(), json!(4));
                doc.metadata
                    .insert("assistant_turn_spans".into(), json!(spans));
                doc.metadata.insert(
                    "message_times".into(),
                    json!({
                       "1":"2026-03-05T07:00:00Z","2":"2026-03-05T07:00:00Z",
                       "3":"2026-03-05T07:00:00Z","4":"2026-03-05T07:00:00Z"
                    }),
                );
                doc.metadata.insert(
                    "content_hash".into(),
                    json!(hex::encode(Sha256::digest(&doc.content))),
                );
            }
        }
        "missing_clock" => {
            docs[1].metadata.remove("message_times");
        }
        "future_time" => {
            docs[2]
                .metadata
                .insert("message_times".into(), json!({"1":"2027-01-01T00:00:00Z"}));
        }
        "irregular_time" => {
            docs[2]
                .metadata
                .insert("message_times".into(), json!({"1":"tomorrow"}));
        }
        "missing_role" => {
            docs[0].metadata.remove("user_turn_spans");
        }
        "unknown_author" => {
            docs[0]
                .metadata
                .insert("message_speakers".into(), json!({}));
        }
        "changed_last_role" => {
            docs[0].metadata.get_mut("assistant_turn_spans").unwrap()[0]["sequence"] = json!(3);
        }
        "anonymous_witness" => docs[2].generation_id.clear(),
        "foreign_extra" => docs[2].workspace_id = "other".into(),
        "different_user" => docs[0].user_id = "else".into(),
        "different_scope" => docs[1].partition_id = "private".into(),
        "foreign_generation" => docs[2].generation_id = "previous".into(),
        "private_extra" => docs[2].partition_id = "private".into(),
        "same_source" => docs[1].conversation_id = docs[0].conversation_id.clone(),
        "stale" => docs[1].content.push(' '),
        "clipped" => {
            docs[2].metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(6);
        }
        "unknown_turn" => {
            docs[1].metadata.insert("end_sequence".into(), json!(3));
        }
        "edited" => {
            docs[1] = segment(1, &f.anchor, &format!("{reply}."), false);
        }
        "invalid_reply" => {
            docs[1].metadata.remove("assistant_turn_spans");
        }
        "wrong_role" => {
            docs[2].metadata.remove("user_turn_spans");
        }
        "missing_revision" => {
            docs[0].metadata.remove("source_conversation_revision");
        }
        "different_position" => {
            docs[1].metadata.insert("start_sequence".into(), json!(2));
        }
        "speaker" | "speaker_extra" => {
            let i = if flag == "speaker" { 1 } else { 2 };
            docs[i]
                .metadata
                .insert("message_speakers".into(), json!({"1":2}));
        }
        _ => {}
    }
    docs
}

#[test]
fn exact_repeated_replies_protect_every_user_position_and_restore_at_a_larger_budget() {
    let cases = fixture();
    let day = NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();
    let mut bad = vec![];
    for (i, t) in cases.forms.iter().enumerate() {
        for key in &cases.flags {
            let mut input = query();
            let flag = key.as_str();
            input.top_n = 2;
            input.query = match flag {
                "assistant_question" => format!("In your reply, {}", t.query),
                "historical_answer" => "What did the guide say?".into(),
                _ => t.query.clone(),
            };
            let candidates = dossier(t, flag);
            let mut primary = candidates[..2].to_vec();
            if flag == "stored_only" {
                primary[1].node_id = "unranked".into();
            }
            let ranked = if flag == "missing_witness" { 2 } else { 3 };
            for evidence in [true, false] {
                let ctx = Context {
                    pool: ExcerptPool::new(&input, day, &candidates, ranked),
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
                let expected = matches!(flag, "exact" | "extra_turn");
                ctx.complete_reports(&mut current, size);
                if (current.records.len() == 1) != expected {
                    bad.push((i, flag, evidence));
                    continue;
                }
                if !expected {
                    assert_eq!(current.text, text, "{flag}");
                    continue;
                }
                assert_eq!(current.text.matches(t.anchor.as_str()).count(), 2);
                assert_eq!(current.text.matches(t.extra.as_str()).count(), 1);
                if flag == "extra_turn" {
                    assert_eq!(current.text.matches("Please keep a copy").count(), 2);
                }
                assert!(estimate_evidence_tokens(&current.text) <= size);
                assert!(current.text.contains("2026-03-02") && current.text.contains("2026-03-03"));
                let views = ctx.pool.views(&current.quotes);
                assert_eq!(views.len(), 2);
                assert_eq!(views[0].conversation_id, candidates[1].conversation_id);
                assert_eq!(views[1].conversation_id, candidates[2].conversation_id);
                assert!(!views.iter().any(|v| v.content.contains("assistant: ")));
                let mut expanded = candidates.clone();
                ctx.expand(&mut current, &mut expanded, &[], &[], size + 1800);
                assert_eq!(current.records.len(), 3);
                assert_eq!(current.text.matches(t.anchor.as_str()).count(), 2);
                assert!(current.text.contains(&t.extra));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn a_small_increase_cannot_spend_the_repeated_reply_on_an_unrelated_payment() {
    let cases = fixture();
    let day = NaiveDate::from_ymd_opt(2026, 5, 25).unwrap();
    let mut violations = vec![];
    let mut restored = 0;
    let mut checked = 0;
    for (i, t) in cases.forms.iter().enumerate() {
        for follow in [false, true] {
            for copies in [12, 26, 43] {
                let mut input = query();
                input.top_n = 2;
                input.query = t.query.clone();
                let mut docs = dossier(t, if follow { "extra_turn" } else { "exact" });
                let reply = t.reply.repeat(copies);
                for (r, doc) in docs[..2].iter_mut().enumerate() {
                    *doc = segment(r, &t.anchor, &reply, follow);
                }
                let other = "I paid $83 to fix the sink.";
                docs.push(segment(3, other, "Thank you.", false));
                let base = &docs[..2];
                for evidence in [true, false] {
                    let ctx = Context {
                        pool: ExcerptPool::new(&input, day, &docs, docs.len()),
                        evidence,
                    };
                    let text = if evidence {
                        build_evidence_system_prompt(base)
                    } else {
                        build_injection_system_prompt(base)
                    };
                    let size = estimate_evidence_tokens(&text);
                    for delta in [1, 2, 5, 12, 25, 43, 73, 110, 500, 1600] {
                        let render = || {
                            ctx.render(
                                base.to_vec(),
                                text.clone(),
                                size,
                                QuotePlan::Expand(&Selection::default()),
                            )
                        };
                        let mut prior = render();
                        let mut next = render();
                        ctx.complete_reports(&mut next, size);
                        if next.records.len() != 1 {
                            continue;
                        }
                        checked += 1;
                        let mut head = base.to_vec();
                        ctx.expand(&mut prior, &mut head, &[], &[], size + delta);
                        ctx.expand(&mut next, &mut head, &[], &[], size + delta);
                        if !next.text.contains(&t.extra)
                            || next.text.matches(t.anchor.as_str()).count() != 2
                            || estimate_evidence_tokens(&next.text) > size + delta
                            || next.text.contains(other) && !prior.text.contains(other)
                        {
                            violations.push((i, follow, copies, delta, evidence));
                        }
                        if delta == 1600 && next.records.len() == 2 {
                            restored += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(
        checked >= 160 && restored * 10 == checked,
        "{checked} checked {restored} restored"
    );
    assert!(
        violations.is_empty(),
        "{} leaks {:?}",
        violations.len(),
        &violations[..violations.len().min(4)]
    );
}
