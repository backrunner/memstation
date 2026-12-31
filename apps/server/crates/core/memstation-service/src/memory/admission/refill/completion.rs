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

#[tokio::test]
async fn shared_primary_clocks_preserve_literal_lines_and_exact_views() {
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    let f = fixture();
    let case = &f["completion"];
    for variant in ["time", "fraction", "same_instant", "missing"] {
        let mut doc = source(
            "archived",
            &[
                case["literal"].clone(),
                f["reply"].clone(),
                case["later"].clone(),
            ],
        );
        doc.revision = 2;
        doc.metadata.insert(
            "message_times".into(),
            json!({"1":case["time"], "3":case[variant]}),
        );
        doc.metadata
            .insert("message_speakers".into(), json!({"1":1,"3":2}));
        let input = query(&doc);
        let pool = vec![doc.clone()];
        let head = vec![source("lead", &[f["primary"].clone()])];
        let initial = engine
            .pack_primary(&input, &pool, head.clone(), 2048, true)
            .await
            .unwrap();
        assert_eq!(initial.records.len(), 2);
        assert_eq!(
            initial.records[1].metadata["excerpt_sequences"],
            case["positions"]
        );
        assert!(!initial.prompt.contains(case["shared"].as_str().unwrap()));
        let stamp = format_group_stamp(&pool[0], 2);
        let (views, text) = engine
            .pack_injection(
                &input,
                engine.now().date_naive(),
                pool.clone(),
                head,
                2048,
                true,
            )
            .await
            .unwrap();
        assert_eq!(views, initial.records);
        assert!(text.contains(case["literal"].as_str().unwrap()));
        assert!(text.contains("C2-P1 user:") && text.contains("C2-P2 user:"));
        if variant == "time" {
            assert_eq!(
                text.matches(case["shared"].as_str().unwrap()).count(),
                case["compact_occurrences"].as_u64().unwrap() as usize
            );
            assert!(text.len() < initial.prompt.len());
            assert!(estimate_evidence_tokens(&text) <= estimate_evidence_tokens(&initial.prompt));
        } else if variant == "missing" {
            assert_eq!(text, initial.prompt);
        } else {
            let short = f["dated_groups"]["heading"].as_str().unwrap();
            assert_eq!(text, initial.prompt.replacen(&stamp, short, 1));
            assert!(!text.contains(case["shared"].as_str().unwrap()));
        }
    }
}

#[test]
fn deferred_clock_never_replaces_an_unrelated_or_shifted_section() {
    let f = fixture();
    fn reserve(doc: &MemoryDocument) -> (Vec<MemoryDocument>, String, Option<ClockPatch<'_>>) {
        let f = fixture();
        let mut views = vec![source("lead", &[f["primary"].clone()])];
        let mut prompt = build_injection_system_prompt(&views);
        let clocks = supplement_injection(
            &query(doc),
            std::slice::from_ref(doc),
            &mut views,
            &mut prompt,
            &limits(2048),
            None,
        );
        (views, prompt, clocks)
    }
    // This larger fixture includes a fourth, undated message in the primary section.
    let undated = original();
    let (views, _, missing) = reserve(&undated);
    assert_eq!(views[1].metadata["excerpt_sequences"], json!([1, 3, 4]));
    assert!(missing.is_none());

    let case = &f["completion"];
    let mut doc = source(
        "timed",
        &[
            case["literal"].clone(),
            f["reply"].clone(),
            case["later"].clone(),
        ],
    );
    doc.revision = 2;
    doc.metadata.insert(
        "message_times".into(),
        json!({"1":case["time"], "3":case["time"]}),
    );
    let (views, mut prompt, clocks) = reserve(&doc);
    assert_eq!(views[1].metadata["excerpt_sequences"], case["positions"]);
    let clocks = clocks.expect("both displayed turns have the same timestamp");
    let mut changed = format!("unrelated {prompt}");
    let unchanged = changed.clone();
    assert!(!clocks.apply(&mut changed, 0));
    assert_eq!(changed, unchanged);
    assert!(!clocks.apply(&mut prompt, usize::MAX));
    let mut shifted = prompt[1..].to_owned();
    assert!(clocks.apply(&mut shifted, 1));
    assert!(shifted.contains(f["completion"]["shared"].as_str().unwrap()));
    assert!(!clocks.apply(&mut shifted, 1));
}

#[test]
fn fully_timed_groups_recover_space_only_after_the_last_reservation() {
    use crate::memory::user_turns::complete_after_compaction;
    let f = fixture();
    let case = &f["dated_groups"];
    // Both missing turns must cost the same so neither fits the shortfall.
    assert_eq!(
        case["first_update"].as_str().unwrap().len(),
        case["later_update"].as_str().unwrap().len()
    );
    let mut doc = source(
        "schedule",
        &[
            case["literal"].clone(),
            f["reply"].clone(),
            f["additional"].clone(),
            case["first_update"].clone(),
            case["later_update"].clone(),
        ],
    );
    doc.revision = 1;
    doc.metadata
        .insert("session_started_at".into(), case["session"].clone());
    doc.metadata.insert(
        "message_times".into(),
        json!({"1":case["message"],"3":case["message"],"4":case["message"],"5":case["message"]}),
    );
    let input = query(&doc);
    let pool = std::slice::from_ref(&doc);
    let mut records = vec![source("lead", &[f["primary"].clone()])];
    let mut prompt = build_injection_system_prompt(&records);
    // Reserve exactly the first two lines. The third is affordable only
    // after the group no longer needs the session fallback.
    let group = format_group_stamp(&doc, 2);
    let line = |n| format_excerpt_line(&doc, n, quote(&doc, n).1, 2);
    let mut opts = limits(2048);
    opts.max_bytes = prompt.len()
        + 1
        + MEMORY_READING_GUIDANCE.len()
        + "\n\nUser excerpts (conversation, date, position, replies omitted)\n".len()
        + group.len()
        + line(1).len()
        + line(3).len();
    let patch = supplement_injection(&input, pool, &mut records, &mut prompt, &opts, None).unwrap();
    assert_eq!(records[1].metadata["excerpt_sequences"], case["shown"]);
    assert!(patch.apply(&mut prompt, 0));
    let mut changed = format!("!{prompt}");
    let unchanged = changed.clone();
    assert!(!patch.sessions.apply(&mut changed, 0));
    assert_eq!(changed, unchanged);
    let mut exact = limits(2048);
    let shorter = prompt.replacen(&group, case["heading"].as_str().unwrap(), 1);
    let reservation = format!("{shorter}{group}{}", line(4));
    exact.max_bytes = reservation.len();
    exact.max_estimated_tokens = estimate_evidence_tokens(&reservation);
    let run = |text: &str, limits: EvidenceOptions| {
        let (mut views, mut text) = (records.clone(), text.to_owned());
        complete_after_compaction(&input, pool, &mut views, &mut text, &limits, 2..2, true);
        (views, text)
    };
    assert_eq!(
        run(&prompt, exact.clone()),
        (records.clone(), prompt.clone())
    );
    assert!(patch.sessions.apply(&mut prompt, 0));
    assert_eq!(prompt, shorter);
    let (views, text) = run(&prompt, exact.clone());
    assert_eq!(views[1].metadata["excerpt_sequences"], case["complete"]);
    assert_eq!(
        text.matches(case["first_update"].as_str().unwrap()).count(),
        1
    );
    let heading = case["heading"].as_str().unwrap();
    assert_eq!(json!(text.matches(heading).count()), case["split_headers"]);
    assert!(text.contains(case["literal"].as_str().unwrap()));
    let mut joined = prompt.clone();
    let mut final_views = records.clone();
    let last = complete_after_compaction(
        &input,
        pool,
        &mut final_views,
        &mut joined,
        &exact,
        2..2,
        true,
    );
    assert_eq!(joined, text);
    let sections = [patch.sessions, last];
    let mut edited = joined.replace(case["first_update"].as_str().unwrap(), "changed");
    let original = edited.clone();
    assert!(crate::memory::user_turns::join_dated_groups(&mut edited, &sections).is_none());
    assert_eq!(edited, original);
    let slots = crate::memory::user_turns::join_dated_groups(&mut joined, &sections).unwrap();
    assert_eq!(views, final_views);
    assert_eq!(
        json!(joined.matches(heading).count()),
        case["joined_headers"]
    );
    let shared = case["joined_clock"].as_str().unwrap();
    assert!(joined.contains(shared));
    assert!(joined.len() < text.len());
    let restored = joined
        .replacen(shared, "#1,#3=2024-02-16 Fri 13:42:00+02:00", 1)
        .replacen(
            "#4 user: ",
            &format!("{heading}#4 2024-02-16 Fri 13:42:00+02:00 user: "),
            1,
        );
    assert_eq!(restored, text);
    let complete = joined
        .replacen(shared, case["expanded_clock"].as_str().unwrap(), 1)
        .replacen(
            &format!("\n{MEMORY_READING_GUIDANCE}"),
            &format!(
                "#5 user: {}\n\n{MEMORY_READING_GUIDANCE}",
                case["later_update"].as_str().unwrap()
            ),
            1,
        );
    let mut room = limits(2048);
    room.max_bytes = complete.len();
    room.max_estimated_tokens = estimate_evidence_tokens(&complete);
    assert!(complete.len() <= text.len());
    assert!(room.max_estimated_tokens <= estimate_evidence_tokens(&text));
    let mut query = input.clone();
    query.query = case["expanded_query"].as_str().unwrap().into();
    let mut redundant = text.clone();
    let mut preserved = views.clone();
    let prior = crate::memory::user_turns::join_dated_groups(&mut redundant, &sections).unwrap();
    prior.complete(&input, pool, &mut preserved, &mut redundant, &room, 2..2);
    assert_eq!((redundant, preserved), (joined.clone(), views.clone()));
    let mut altered = joined.replace(case["first_update"].as_str().unwrap(), "changed");
    let mut unchanged = views.clone();
    let saved = altered.clone();
    slots.complete(&query, pool, &mut unchanged, &mut altered, &room, 2..2);
    assert_eq!((altered, unchanged), (saved, views.clone()));
    for (bytes, tokens, historical) in [(1, 0, false), (0, 1, false), (0, 0, true)] {
        let mut bound = room.clone();
        bound.max_bytes -= bytes;
        bound.max_estimated_tokens -= tokens;
        let mut guarded = query.clone();
        if historical {
            guarded.as_of = Some(chrono::Utc::now());
        }
        let (mut copy, mut shown) = (text.clone(), views.clone());
        let planned = crate::memory::user_turns::join_dated_groups(&mut copy, &sections).unwrap();
        planned.complete(&guarded, pool, &mut shown, &mut copy, &bound, 2..2);
        assert_eq!((copy, shown), (joined.clone(), views.clone()));
    }
    let mut joined = text.clone();
    let planned = crate::memory::user_turns::join_dated_groups(&mut joined, &sections).unwrap();
    planned.complete(&query, pool, &mut final_views, &mut joined, &room, 2..2);
    assert_eq!(joined, complete);
    assert_eq!(
        final_views[1].metadata["excerpt_sequences"],
        case["expanded"]
    );
    for bound in [
        EvidenceOptions {
            max_bytes: exact.max_bytes - 1,
            ..exact.clone()
        },
        EvidenceOptions {
            max_estimated_tokens: exact.max_estimated_tokens - 1,
            ..exact.clone()
        },
    ] {
        assert_eq!(run(&prompt, bound), (records.clone(), prompt.clone()));
    }
}

#[test]
fn joining_late_turns_respects_positions_source_boundaries_and_exact_times() {
    use crate::memory::user_turns::{complete_after_compaction, join_dated_groups};
    let f = fixture();
    let case = &f["completion"];
    for variant in [
        "time",
        "same_instant",
        "fraction",
        "missing",
        "other_revision",
    ] {
        // The earlier line must exceed the first allowance even when undated.
        let earlier = json!(case["earlier"].as_str().unwrap().repeat(2));
        let mut doc = source(
            "schedule",
            &[earlier, f["reply"].clone(), case["later"].clone()],
        );
        doc.revision = 2;
        doc.metadata.insert(
            "message_times".into(),
            json!({"1":case[if variant == "other_revision" { "time" } else { variant }],"3":case["time"]}),
        );
        doc.metadata
            .insert("message_speakers".into(), json!({"1":1,"3":2}));
        let input = query(&doc);
        let pool = std::slice::from_ref(&doc);
        let mut views = vec![source("lead", &[f["primary"].clone()])];
        let mut prompt = build_injection_system_prompt(&views);
        let mut opts = limits(2048);
        opts.max_bytes = prompt.len()
            + 1
            + MEMORY_READING_GUIDANCE.len()
            + "\n\nUser excerpts (conversation, date, position, replies omitted)\n".len()
            + format_group_stamp(&doc, 2).len()
            + format_excerpt_line(&doc, 3, quote(&doc, 3).1, 2).len();
        let patch =
            supplement_injection(&input, pool, &mut views, &mut prompt, &opts, None).unwrap();
        assert_eq!(views[1].metadata["excerpt_sequences"], json!([3]));
        assert!(patch.sessions.apply(&mut prompt, 0));
        let boundary = prompt.find(MEMORY_READING_GUIDANCE).unwrap() - 1;
        let mut later_doc = doc.clone();
        if variant == "other_revision" {
            later_doc.metadata.insert(
                "source_conversation_revision".into(),
                json!(
                    doc.metadata["source_conversation_revision"]
                        .as_i64()
                        .unwrap()
                        + 1
                ),
            );
            views[1] = excerpt_view(&later_doc, vec![quote(&later_doc, 3)]);
        }
        let late = complete_after_compaction(
            &input,
            std::slice::from_ref(&later_doc),
            &mut views,
            &mut prompt,
            &limits(2048),
            2..2,
            true,
        );
        assert_eq!(views[1].metadata["excerpt_sequences"], case["positions"]);
        let before = prompt.clone();
        let sections = [patch.sessions, late];
        let mut linked = prompt.clone();
        linked.insert_str(
            boundary,
            "\n\nRelated source excerpts (intervening turns omitted)\nassistant: preserved\n",
        );
        let keep = linked.clone();
        assert!(join_dated_groups(&mut linked, &sections).is_none());
        assert_eq!(linked, keep);
        assert_eq!(
            join_dated_groups(&mut prompt, &sections).is_some(),
            variant == "time"
        );
        if variant == "time" {
            assert!(prompt.contains(case["shared"].as_str().unwrap()));
            assert!(prompt.find("#1 C2-P1").unwrap() < prompt.find("#3 C2-P2").unwrap());
        } else {
            assert_eq!(prompt, before);
        }
        assert!(prompt.contains(case["earlier"].as_str().unwrap()));
    }
}

#[test]
fn recovered_room_keeps_the_original_linked_range_and_rejects_time_filters() {
    use crate::memory::user_turns::complete_after_compaction;
    let f = fixture();
    let doc = original();
    let mut other = original();
    other.node_id.push_str("-other");
    other.id.push_str("-other");
    other.conversation_id.push_str("-other");
    for r in &mut other.source_refs {
        r.message_id.push_str("-other");
    }
    let mut input = query(&doc);
    let (mut views, text) = prior(&doc);
    let linked = excerpt_view(&other, vec![quote(&other, 3)]);
    views.push(linked.clone());
    let pool = [doc, other];
    let saved = (views.clone(), text.clone());
    let run = |input: &SearchInput, opts: EvidenceOptions| {
        let (mut views, mut prompt) = saved.clone();
        complete_after_compaction(input, &pool, &mut views, &mut prompt, &opts, 2..3, false);
        (views, prompt)
    };
    input.as_of = Some(chrono::Utc::now());
    assert_eq!(run(&input, limits(2048)), saved);
    input.as_of = None;
    let (result, prompt) = run(&input, limits(2048));
    assert_eq!(result[2], linked);
    assert_eq!(
        result[1].metadata["excerpt_sequences"],
        f["completion"]["positions"]
    );
    assert_eq!(prompt.matches("\n\nUser excerpts (").count(), 2);
    let mut exact = limits(2048);
    exact.max_bytes = prompt.len() - 1;
    assert_eq!(run(&input, exact), saved);
    let mut exact = limits(2048);
    exact.max_estimated_tokens = estimate_evidence_tokens(&prompt) - 1;
    assert_eq!(run(&input, exact), saved);
}

#[tokio::test]
async fn dated_refill_offsets_follow_both_earlier_clock_replacements() {
    let f = fixture();
    let case = &f["dated_groups"];
    let budget = f["window"].as_u64().unwrap() as usize;
    let count = f["sources"].as_u64().unwrap() as usize;
    // Even one turn per source must exceed the primary excerpt ceiling.
    let padding = "x".repeat(f["first_pass_bytes"].as_u64().unwrap() as usize);
    assert!(count * padding.len() > MAX_SUPPLEMENT_BYTES);
    let mut head = source("lead", &[f["primary"].clone(), f["reply"].clone()]);
    head.metadata.insert(
        "message_times".into(),
        json!({"1":case["message"],"2":case["message"]}),
    );
    let input = query(&head);
    let pool: Vec<_> = (0..count)
        .map(|i| {
            let mut doc = source(
                &format!("schedule-{i}"),
                &[
                    json!(format!("{} {padding}", case["literal"].as_str().unwrap())),
                    f["reply"].clone(),
                    json!(format!("{} {padding}", case["extra"].as_str().unwrap())),
                ],
            );
            doc.revision = 1;
            doc.metadata
                .insert("session_started_at".into(), case["session"].clone());
            doc.metadata.insert(
                "message_times".into(),
                json!({"1":case["message"],"3":case["message"]}),
            );
            doc
        })
        .collect();
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    let first = engine
        .pack_primary(&input, &pool, vec![head.clone()], budget, true)
        .await
        .unwrap();
    assert!(first.records.len() > 1 && first.records.len() < count + 1);
    let (views, prompt) = engine
        .pack_injection(
            &input,
            engine.now().date_naive(),
            pool,
            vec![head],
            budget as i32,
            true,
        )
        .await
        .unwrap();
    assert_eq!(views.len(), count + 1);
    assert!(prompt.contains("C1 #1-2=2024-02-16"));
    assert!(prompt.contains("#1,#3=2024-02-16"));
    assert_eq!(
        prompt.matches(case["literal"].as_str().unwrap()).count(),
        count
    );
    assert_eq!(prompt.matches(" session ").count(), count);
    assert!(
        views[1..]
            .iter()
            .all(|d| d.metadata["excerpt_sequences"] == case["shown"])
    );
    assert!(estimate_evidence_tokens(&prompt) <= budget && prompt.len() <= budget * 4);
}

#[tokio::test]
async fn session_fallback_is_local_to_the_generated_user_group() {
    let f = fixture();
    let case = &f["dated_groups"];
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    for mixed in [false, true] {
        let mut lines = vec![case["literal"].clone()];
        if mixed {
            lines.extend([f["reply"].clone(), case["extra"].clone()]);
        }
        let mut doc = source("calendar", &lines);
        doc.revision = 1;
        doc.metadata
            .insert("session_started_at".into(), case["session"].clone());
        doc.metadata
            .insert("message_times".into(), json!({"1":case["message"]}));
        let input = query(&doc);
        let head = vec![source("lead", &[f["primary"].clone()])];
        let pool = vec![doc];
        let original = engine
            .pack_primary(&input, &pool, head.clone(), 2048, true)
            .await
            .unwrap();
        let stamp = format_group_stamp(&pool[0], 2);
        let (views, text) = engine
            .pack_injection(
                &input,
                engine.now().date_naive(),
                pool.clone(),
                head,
                2048,
                true,
            )
            .await
            .unwrap();
        assert_eq!(views, original.records);
        assert!(text.contains(case["literal"].as_str().unwrap()));
        assert!(text.contains("2024-02-16 Fri 13:42:00+02:00"));
        // One extra copy belongs to the literal body.
        let count = text.matches(&stamp).count() - 1;
        assert_eq!(
            json!(count),
            case[if mixed {
                "mixed_labels"
            } else {
                "fallback_labels"
            }]
        );
        let restored = text.replacen(case["heading"].as_str().unwrap(), &stamp, 1);
        assert_eq!(restored, original.prompt);
    }
}

#[test]
fn complete_views_keep_their_place_before_a_partial_source() {
    let f = fixture();
    let mut full = source("complete", &[f["additional"].clone()]);
    full.revision = 1;
    let doc = original();
    let input = query(&doc);
    let (mut records, mut text) = prior(&doc);
    let whole = excerpt_view(&full, vec![quote(&full, 1)]);
    let previous = format!(
        "{}{}",
        format_group_stamp(&doc, 2),
        format_excerpt_line(&doc, 3, quote(&doc, 3).1, 2)
    );
    let current = format!(
        "{}{}{}{}",
        format_group_stamp(&full, 2),
        format_excerpt_line(&full, 1, quote(&full, 1).1, 2),
        format_group_stamp(&doc, 3),
        format_excerpt_line(&doc, 3, quote(&doc, 3).1, 3)
    );
    text = text.replace(&previous, &current);
    records.insert(1, whole.clone());
    for invalid in [true, false] {
        let mut partial = doc.clone();
        if invalid {
            partial.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(0);
        }
        let mut selected = records.clone();
        let mut prompt = text.clone();
        let candidates = [full.clone(), partial];
        refill_user_turns(
            &input,
            &candidates,
            &mut selected,
            &mut prompt,
            &limits(2048),
            0,
        );
        if invalid {
            assert_eq!(selected, records);
            assert_eq!(prompt, text);
            continue;
        }
        assert_eq!(selected[1], whole);
        assert_eq!(
            selected[2],
            excerpt_view(&doc, vec![quote(&doc, 1), quote(&doc, 3)])
        );
        assert!(prompt.contains(f["completion"]["after_complete"].as_str().unwrap()));
        let completed = (selected.clone(), prompt.clone());
        refill_user_turns(
            &input,
            &candidates,
            &mut selected,
            &mut prompt,
            &limits(2048),
            0,
        );
        assert_eq!((selected, prompt), completed);
    }
}
