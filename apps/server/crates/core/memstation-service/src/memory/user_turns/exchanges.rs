//! Under pressure, compare a shorter rendering with the complete window.
//! Only verified pairs can trade a reply for additional attributed turns.

use super::*;
use memstation_store::lexical::tokenize_weighted;

/// Quantities, dates and identifiers can answer a question without sharing
/// any search terms. Compare the literal units, including signs and separators.
fn introduces_number(request: &str, answer: &str) -> bool {
    if !answer.contains(char::is_numeric) {
        return false;
    }
    let known: HashSet<_> = request.split_whitespace().collect();
    answer
        .split_whitespace()
        .any(|word| word.contains(char::is_numeric) && !known.contains(word))
}

struct Exchange<'a> {
    users: Vec<MessageSpan>,
    replies: Vec<(Vec<String>, &'a str)>,
    can_shorten: bool,
}

/// Check every byte and role using the indexed message boundaries. A string
/// such as "assistant: ..." inside a user message cannot define a new turn.
fn exchange<'a>(
    input: &SearchInput,
    doc: &'a MemoryDocument,
    terms: &HashSet<String>,
) -> Option<Exchange<'a>> {
    let raw = doc.metadata.get("assistant_turn_spans")?;
    let users = quotable_spans(input, doc);
    let replies = Vec::<MessageSpan>::deserialize(raw).ok()?;
    if users.is_empty() || replies.is_empty() || metadata_bool(&doc.metadata, "source_context") {
        return None;
    }
    let mut start = 0;
    let mut seq = doc.metadata.get("start_sequence")?.as_i64()?;
    let mut pairs = Vec::with_capacity(replies.len());
    let mut can_shorten = true;
    let mut answers = replies.iter().peekable();
    for user in &users {
        if user.start != start || i64::from(user.sequence) != seq {
            return None;
        }
        start = user.end.checked_add(1)?;
        seq += 1;
        // Consecutive user statements and trailing corrections have no
        // reply to remove. They still must be quoted in their entirety.
        let Some(reply) = answers.next_if(|r| i64::from(r.sequence) == seq) else {
            continue;
        };
        if reply.start != start {
            return None;
        }
        let request = doc
            .content
            .get(user.start..user.end)?
            .strip_prefix("user: ")?;
        let answer = doc
            .content
            .get(reply.start..reply.end)?
            .strip_prefix("assistant: ")?;
        if answer.trim().is_empty() {
            return None;
        }
        let mut words: Vec<_> = tokenize_weighted(request)
            .into_iter()
            .map(|(word, _)| word)
            .collect();
        words.sort_unstable();
        words.dedup();
        can_shorten = can_shorten
            && answer.len() > request.len()
            && !introduces_number(request, answer)
            && words.iter().any(|t| terms.contains(t))
            && (terms.iter().all(|t| words.binary_search(t).is_ok())
                || !tokenize_weighted(answer)
                    .iter()
                    .any(|(t, _)| terms.contains(t) && words.binary_search(t).is_err()));
        pairs.push((words, answer));
        start = reply.end.checked_add(1)?;
        seq += 1;
    }
    (answers.next().is_none()
        && start - 1 == doc.content.len()
        && seq - 1 == doc.metadata.get("end_sequence")?.as_i64()?)
    .then_some(Exchange {
        users,
        replies: pairs,
        can_shorten,
    })
}

pub(super) fn rebalance<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    (whole, excerpts): (&[MemoryDocument], &[MemoryDocument]),
    prompt: &str,
    guided: bool,
    render: Renderer,
) -> Option<(Vec<MemoryDocument>, String, Option<ClockPatch<'a>>)> {
    let first = whole
        .iter()
        .position(|d| d.memory_type == MemoryType::Segment)?;
    if !whole[first + 1..]
        .iter()
        .any(|d| d.metadata.contains_key("assistant_turn_spans"))
    {
        return None;
    }
    let terms = extract_query_terms(&input.query).into_iter().collect();
    let exchanges: Vec<_> = whole.iter().map(|d| exchange(input, d, &terms)).collect();
    // The same request can receive different answers at different times.
    // Keep all such responses, including when none repeats the query terms.
    let mut responses: HashMap<&[String], Option<&str>> = HashMap::new();
    for item in exchanges.iter().flatten() {
        for (request, answer) in &item.replies {
            let prior = responses.entry(request).or_insert(Some(answer));
            if *prior != Some(answer) {
                *prior = None;
            }
        }
    }
    // A unique answer may provide the entire fact even when it shares no
    // query terms. Only a complete, retained assistant turn can stand in for
    // another copy. Never infer redundancy from a substring in a user turn.
    let mut shown = HashSet::new();
    let mut required = RequiredTurns::new();
    let mut retained = Vec::with_capacity(whole.len());
    let mut replies = 0;
    for (rank, (doc, item)) in whole.iter().zip(&exchanges).enumerate() {
        if rank > first
            && let Some(item) = item
            && item.can_shorten
            && item
                .replies
                .iter()
                .all(|(words, text)| responses[words.as_slice()].is_some() && shown.contains(text))
        {
            replies += item.replies.len();
            for user in &item.users {
                required.insert((source_key(doc), doc.id.as_str(), user.sequence));
            }
        } else {
            if let Some(item) = item
                && !doc.metadata.contains_key("overlap_prefix")
            {
                shown.extend(item.replies.iter().map(|(_, text)| *text));
            }
            retained.push(doc);
        }
    }
    if replies == 0 {
        return None;
    }
    for doc in excerpts {
        for n in doc.metadata.get("excerpt_sequences")?.as_array()? {
            required.insert((
                source_key(doc),
                doc.id.as_str(),
                i32::try_from(n.as_i64()?).ok()?,
            ));
        }
    }

    let mut retained: Vec<_> = retained.into_iter().cloned().collect();
    let mut text = render(&retained);
    let offset = text.strip_suffix(MEMORY_FOOTER)?.len();
    if guided {
        text.insert_str(offset, &format!("\n{MEMORY_READING_GUIDANCE}"));
    }
    let limits = EvidenceOptions {
        max_bytes: prompt.len(),
        max_estimated_tokens: estimate_evidence_tokens(prompt),
        ..Default::default()
    };
    let groups = pack_turns(
        input,
        candidates,
        &retained,
        Space::remaining(&text, &limits),
        &required,
    );
    let (views, clocks) = append_reserved(candidates, groups, &mut text, offset);
    let turns: usize = views
        .iter()
        .filter_map(|d| d.metadata.get("excerpt_sequences")?.as_array())
        .map(Vec::len)
        .sum();
    if turns <= required.len() + replies {
        return None;
    }
    if text.len() > limits.max_bytes
        || estimate_evidence_tokens(&text) > limits.max_estimated_tokens
    {
        return None;
    }
    retained.extend(views);
    Some((retained, text, clocks))
}
