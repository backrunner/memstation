use super::*;
use crate::memory::user_turns::{
    excerpt_view, format_excerpt_line, format_group_stamp, verified_spans,
};

fn original() -> MemoryDocument {
    let f = fixture();
    let case = &f["completion"];
    let mut doc = source(
        "delivery",
        &[
            case["earlier"].clone(),
            f["reply"].clone(),
            case["later"].clone(),
            f["unrelated"].clone(),
        ],
    );
    doc.revision = 2;
    doc.metadata.insert(
        "message_times".into(),
        json!({"1":case["time"],"3":case["time"]}),
    );
    doc.metadata
        .insert("message_speakers".into(), json!({"1":1,"3":2}));
    let mut part = doc.source_refs[0].clone();
    part.part_index = 1;
    doc.source_refs.insert(1, part);
    doc
}

fn quote(doc: &MemoryDocument, n: i32) -> (i32, &str) {
    let span = verified_spans(doc)
        .into_iter()
        .find(|s| s.sequence == n)
        .unwrap();
    (n, &doc.content[span.start..span.end])
}

fn prior(doc: &MemoryDocument) -> (Vec<MemoryDocument>, String) {
    with_head(doc, source("lead", &[fixture()["primary"].clone()]))
}

fn with_head(doc: &MemoryDocument, head: MemoryDocument) -> (Vec<MemoryDocument>, String) {
    let shown = quote(doc, 3);
    let body = build_injection_system_prompt(std::slice::from_ref(&head));
    let text = format!(
        "{}\n\nUser excerpts (conversation, date, position, replies omitted)\n{}{}\n{MEMORY_READING_GUIDANCE}{MEMORY_FOOTER}",
        body.strip_suffix(MEMORY_FOOTER).unwrap(),
        format_group_stamp(doc, 2),
        format_excerpt_line(doc, 3, shown.1, 2)
    );
    (vec![head, excerpt_view(doc, vec![shown])], text)
}

#[test]
fn shared_clock_lists_disjoint_positions_and_preserves_the_speakers() {
    let f = fixture();
    let case = &f["completion"];
    for variant in ["time", "fraction", "same_instant", "missing"] {
        let mut doc = original();
        doc.metadata.get_mut("message_times").unwrap()["3"] = case[variant].clone();
        let input = query(&doc);
        let mut selected = vec![source("lead", &[f["primary"].clone()])];
        let mut text = build_injection_system_prompt(&selected);
        refill_user_turns(
            &input,
            std::slice::from_ref(&doc),
            &mut selected,
            &mut text,
            &limits(2048),
            0,
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(
            selected[1],
            excerpt_view(&doc, vec![quote(&doc, 1), quote(&doc, 3)])
        );
        assert!(text.contains("C2-P1 user:") && text.contains("C2-P2 user:"));
        assert_eq!(
            text.contains(case["shared"].as_str().unwrap()),
            variant == "time"
        );
        assert!(!text.contains("#1-3="));
        assert!(text.contains(case["earlier"].as_str().unwrap()));
        assert!(!text.contains(f["reply"].as_str().unwrap()));
    }
}

#[test]
fn completion_keeps_one_ordered_view_with_exact_parts_and_costs() {
    let doc = original();
    let input = query(&doc);
    let (records, before) = prior(&doc);
    let run = |opts: EvidenceOptions| {
        let mut selected = records.clone();
        let mut text = before.clone();
        refill_user_turns(
            &input,
            std::slice::from_ref(&doc),
            &mut selected,
            &mut text,
            &opts,
            0,
        );
        (selected, text)
    };
    let (after, text) = run(limits(2048));
    assert_eq!(after.len(), 2);
    assert_eq!(after[0], records[0]);
    assert_eq!(
        after[1],
        excerpt_view(&doc, vec![quote(&doc, 1), quote(&doc, 3)])
    );
    assert_eq!(after[1].source_refs.len(), 3);
    assert_eq!(
        after[1].metadata["excerpt_sequences"],
        fixture()["completion"]["positions"]
    );
    assert!(text.contains("C2-P1 user:") && text.contains("C2-P2 user:"));
    for n in [1, 3] {
        assert_eq!(text.matches(quote(&doc, n).1).count(), 1);
    }
    let suffix = format!("\n{MEMORY_READING_GUIDANCE}{MEMORY_FOOTER}");
    assert!(text.starts_with(before.strip_suffix(&suffix).unwrap()) && text.ends_with(&suffix));
    let exact = EvidenceOptions {
        max_bytes: text.len(),
        max_estimated_tokens: estimate_evidence_tokens(&text),
        ..Default::default()
    };
    assert_eq!(run(exact.clone()), (after, text));
    for limits in [
        EvidenceOptions {
            max_bytes: exact.max_bytes - 1,
            ..exact.clone()
        },
        EvidenceOptions {
            max_estimated_tokens: exact.max_estimated_tokens - 1,
            ..exact.clone()
        },
    ] {
        assert_eq!(run(limits), (records.clone(), before.clone()));
    }
}

#[test]
fn completion_requires_a_unique_verified_user_view() {
    for case in [
        "linked",
        "node",
        "revision",
        "conversation",
        "source revision",
        "references",
        "speaker",
        "time",
        "quote",
        "positions",
        "hash",
        "duplicate",
        "collision",
        "missing revision",
        "outside scope",
    ] {
        let mut doc = original();
        if case == "missing revision" {
            doc.revision = 0;
        }
        let input = query(&doc);
        let (mut selected, mut text) = prior(&doc);
        let view = &mut selected[1];
        match case {
            "node" => view.node_id.push('x'),
            "revision" => view.revision += 1,
            "conversation" => view.conversation_id.push('x'),
            "source revision" => {
                view.metadata
                    .insert("source_conversation_revision".into(), json!(51));
            }
            "references" => view.source_refs[0].message_id.push('x'),
            "speaker" => view.metadata.get_mut("message_speakers").unwrap()["3"] = json!(7),
            "time" => view.metadata.get_mut("message_times").unwrap()["3"] = Value::Null,
            "quote" => view.content.push('!'),
            "positions" => {
                view.metadata
                    .insert("excerpt_sequences".into(), json!([3, 3]));
            }
            "hash" => doc.content.push('!'),
            "collision" => selected.push(selected[1].clone()),
            "outside scope" => doc.workspace_id.push('x'),
            "linked" | "duplicate" | "missing revision" => {}
            _ => unreachable!(),
        }
        let mut pool = vec![doc];
        if case == "duplicate" {
            pool.push(pool[0].clone());
        }
        let expected = (selected.clone(), text.clone());
        refill_user_turns(
            &input,
            &pool,
            &mut selected,
            &mut text,
            &limits(2048),
            usize::from(case == "linked"),
        );
        assert_eq!((selected, text), expected, "{case}");
    }
}

#[test]
fn linked_reply_and_new_node_survive_completion_of_a_prior_excerpt() {
    let f = fixture();
    let doc = original();
    let input = query(&doc);
    let mut raw = source("other", &[f["linked"].clone(), f["reply"].clone()]);
    raw.revision = 1;
    let mut summary = raw.clone();
    summary.id = "overview".into();
    summary.node_id = "overview-node".into();
    summary.memory_type = MemoryType::Summary;
    summary
        .metadata
        .retain(|k, _| k == "source_conversation_revision");
    summary.content = f["summary"].as_str().unwrap().repeat(40);
    let (mut records, mut text) = with_head(&doc, summary);
    MemoryEngine::append_linked_segments(
        &input,
        &mut records,
        &mut text,
        2048,
        std::slice::from_ref(&raw),
    )
    .unwrap();
    assert_eq!(records.len(), 3);
    let linked = records[2].clone();
    let fresh = source("fresh", &[f["additional"].clone()]);
    let pool = [doc, raw, fresh];
    refill_user_turns(&input, &pool, &mut records, &mut text, &limits(2048), 1);
    assert_eq!(records.len(), 4);
    assert_eq!(
        records[1].metadata["excerpt_sequences"],
        f["completion"]["positions"]
    );
    assert_eq!(records[2], linked);
    assert_eq!(records[3].source_refs, pool[2].source_refs);
    assert_eq!(text.matches(f["reply"].as_str().unwrap()).count(), 1);
    assert_eq!(text.matches("\n\nUser excerpts (").count(), 2);
    assert!(text.contains("C2-P1 user:") && text.contains("[C3 session"));
    let before = (records.clone(), text.clone());
    refill_user_turns(&input, &pool, &mut records, &mut text, &limits(2048), 0);
    assert_eq!((records, text), before);
}

#[test]
fn scarce_space_prefers_distinctive_hits_and_preserves_ties() {
    let f = fixture();
    let case = &f["completion"];
    let mut doc = source(
        "distinct",
        &[
            case["common"].clone(),
            f["reply"].clone(),
            case["later"].clone(),
            case["specific"].clone(),
        ],
    );
    doc.revision = 1;
    let (records, before) = prior(&doc);
    let mut opts = limits(2048);
    opts.max_bytes = before.len()
        + format_group_stamp(&doc, 2).len()
        + format_excerpt_line(&doc, 4, quote(&doc, 4).1, 2).len();
    for (term, shown) in [(&case["specific_query"], [3, 4]), (&f["query"], [1, 3])] {
        let mut input = query(&doc);
        input.query = term.as_str().unwrap().into();
        let mut selected = records.clone();
        let mut text = before.clone();
        refill_user_turns(
            &input,
            std::slice::from_ref(&doc),
            &mut selected,
            &mut text,
            &opts,
            0,
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[1].metadata["excerpt_sequences"], json!(shown));
        assert!(text.len() <= opts.max_bytes);
        for n in shown {
            assert!(text.contains(quote(&doc, n).1));
        }
    }
}
