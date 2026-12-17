//! Limit competing charges when multiple payments identify the requested
//! item. This affects the injected view only, never search or storage.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use memstation_domain::{MemoryDocument, SearchInput};
use memstation_store::lexical::extract_query_terms;
use regex::Regex;

use super::aggregate::{cost_subject, is_calculation};
use super::calendar::without_date_references;
use super::evidence::{MEMORY_READING_GUIDANCE, estimate_evidence_tokens};
use super::salience::{assertions, mentions_price, states_price};
use super::timeline::{source_key, speaker_number};
use super::user_turns::{can_quote, segment_index, verified_spans};

fn is_subject(word: &str) -> bool {
    word.chars().nth(1).is_some()
        && !word.contains('我')
        && !matches!(word, "购买" | "購買" | "买了" | "買了")
}

/// An isolated exchange is eligible only when the complete authenticated
/// source is available. Preserve any substantive follow-up about the topic
/// or a second price. Do not shorten the exchange or infer a speaker.
pub(super) fn isolated_price(
    doc: &MemoryDocument,
    topics: &HashSet<&str>,
    categories: &HashSet<String>,
) -> bool {
    let value = |key| doc.metadata.get(key).and_then(|v| v.as_i64());
    if segment_index(doc) != Some(0)
        || doc.revision <= 0
        || doc
            .metadata
            .get("injection_bucket")
            .and_then(|v| v.as_str())
            != Some("general_search")
        || value("start_sequence") != Some(1)
        || value("end_sequence") != Some(2)
        || ["message_speakers", "overlap_prefix", "overlap_suffix"]
            .iter()
            .any(|key| doc.metadata.contains_key(*key))
    {
        return false;
    }
    let spans = verified_spans(doc);
    let [span] = spans.as_slice() else {
        return false;
    };
    if span.start != 0 || span.sequence != 1 {
        return false;
    }
    let statement = &doc.content["user: ".len()..span.end];
    // Require the expected boundary after the verified first message.
    // A tool result or another unrecognized reply must stay intact.
    let Some(rest) = doc.content[span.end..].strip_prefix("\nassistant: ") else {
        return false;
    };
    if !administrative_reply(rest) {
        return false;
    }
    let example = mentions_price(statement) && example_only(statement);
    if !example && !(states_price(statement) && competing_category(statement, topics).is_some()) {
        return false;
    }
    // A category reference in an answer to a price example can be generic.
    // Require evidence of another item using that category.
    !extract_query_terms(rest)
        .iter()
        .any(|s| topics.contains(s.as_str()) && !(example && categories.contains(s)))
}

// A weekday or a calendar date can anchor a real transaction even when
// there isn't enough context to resolve it into an exact date.
fn dated(text: &str) -> bool {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:mon(?:day)?|tue(?:sday)?|wed(?:nesday)?|thu(?:rsday)?|fri(?:day)?|sat(?:urday)?|sun(?:day)?)\b",
            r"|\b(?:january|february|march|april|may|june|july|august|september|october|november|december)\b",
            r"|\b\d{1,4}[-/]\d{1,2}\b|(?:星期|周|週|礼拜|禮拜)[一二三四五六日天]",
            r"|[一二三四五六七八九十零〇\d]+[年月日号號]",
        )).unwrap()
    });
    DATE.is_match(text) || without_date_references(text) != text
}

// An unknown response can change what was actually paid even without
// mentioning another amount. Restrict omissions to routine filing advice
// and acknowledgments. Each sentence must qualify independently.
fn administrative_reply(rest: &str) -> bool {
    // Accept a bare acknowledgment, never the prefix of an explanation.
    let reply = rest.trim().trim_end_matches(['.', '。', '!', '！']);
    if matches!(reply, "明白" | "明白了" | "知道了" | "了解" | "了解了")
        || reply.eq_ignore_ascii_case("got it")
    {
        return true;
    }
    static ROUTINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:(?:please\s+)?(?:check|keep|save|file|review|verify|retain|record|store)\b",
            r"|(?:thanks?|thank you|noted|understood|okay|ok)\b",
            r"|(?:请|請|建议|建議)?(?:保存|保留|保管|查阅|查閱|检查|檢查|核对|核對|记录|記錄)",
            r"|(?:原文)?已?收到|谢谢|謝謝|好的)",
        ))
        .unwrap()
    });
    static DETAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:refund\w*|credit\w*|correct\w*|reimburs\w*|cancel\w*|",
            r"revers\w*|waiv\w*|includ\w*|paid|charg\w*|spent|instead|mistake|",
            r"deposits?|transferr?\w*|split\w*|share[ds]?|balance|yesterday|today|tomorrow|",
            r"next|last|due|owe|cost|was|were|is|are)\b|\d",
            r"|退[回还還款费費]|更正|抵扣|抵消|优惠|優惠|免[费費]|取消|包含|已付|实付|實付",
            r"|[定订訂押]金|转[账帐移至]|轉[賬帳移至]|分摊|分攤|共用|余额|餘額|昨天|今天|明天|上次|下次|应付|應付|已經|已经|[一二三四五六七八九十两兩]+(?:次|节|節|月|天|周)",
        ))
        .unwrap()
    });
    ROUTINE.is_match(rest.trim_start())
        && !DETAIL.is_match(rest)
        && !mentions_price(rest)
        && !dated(rest)
        && rest
            .split(['.', '。', '!', '！', '?', '？', ';', '；', '\n'])
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .all(|line| ROUTINE.is_match(line))
}

/// The primary replies may fit exactly yet crowd out confirmed matches.
/// For spending, require two additional payments or an unseen payment
/// corroborated by a leading receipt from a different conversation.
/// For frequency, require two sources and at least one unseen position.
pub(super) fn need_space(
    input: &SearchInput,
    head: &[MemoryDocument],
    candidates: &[MemoryDocument],
    spare: usize,
) -> bool {
    if candidates.len() <= head.len() || !is_calculation(&input.query) {
        return false;
    }
    let count = super::aggregate::counts_occasions(&input.query);
    let terms = if count {
        HashSet::new()
    } else {
        let Some(subject) = cost_subject(&without_date_references(&input.query)) else {
            return false;
        };
        let terms: HashSet<_> = extract_query_terms(&subject)
            .into_iter()
            .filter(|s| is_subject(s))
            .collect();
        if terms.is_empty() {
            return false;
        }
        terms
    };
    let mut sources = HashMap::new();
    let mut positions = HashSet::new();
    let mut entries = Vec::new();
    let mut costs = Vec::new();
    let mut conversations = Vec::new();
    // Visit the head first so overlapping positions already shown by a
    // full record contribute to corroboration but cost no extra space.
    for (index, doc) in head.iter().chain(candidates).enumerate() {
        if !can_quote(input, doc) {
            continue;
        }
        let source = *sources.entry(source_key(doc)).or_insert_with(|| {
            conversations.push(doc.conversation_id.as_str());
            conversations.len() - 1
        });
        for span in verified_spans(doc) {
            if speaker_number(doc, span.sequence).is_some()
                || !positions.insert((source, span.sequence))
            {
                continue;
            }
            let text = &doc.content[span.start..span.end];
            entries.push(Entry {
                position: costs.len(),
                source,
                sequence: span.sequence,
                text: &text["user: ".len()..],
            });
            costs.push(if index < head.len() {
                0
            } else {
                estimate_evidence_tokens(text)
            });
        }
    }
    let mut needed = estimate_evidence_tokens(MEMORY_READING_GUIDANCE);
    if count {
        let extra = activities(&input.query, entries.into_iter())
            .direct
            .into_iter()
            .map(|i| costs[i])
            .sum::<usize>();
        return extra > 0 && needed + extra > spare;
    }

    let mut pending = None;
    for entry in &entries {
        let cost = costs[entry.position];
        if cost == 0 || !states_price(entry.text) {
            continue;
        }
        let mut hits = extract_query_terms(entry.text);
        hits.retain(|s| terms.contains(s));
        if hits.is_empty() {
            continue;
        }
        needed += cost;
        if pending.is_some() && needed > spare {
            return true;
        }
        pending = Some((entry.position, hits));
    }
    if needed <= spare || reported_or_proposed(&input.query) {
        return false;
    }
    let Some((position, hits)) = pending else {
        return false;
    };
    let source = conversations[entries[position].source];
    let supported = entries.iter().any(|entry| {
        costs[entry.position] == 0
            && conversations[entry.source] != source
            && states_price(entry.text)
            && extract_query_terms(entry.text)
                .iter()
                .any(|t| hits.contains(t))
    });
    // One unrelated receipt must not evict otherwise complete replies.
    // Reuse the omission check with the same authenticated positions.
    supported
        && !distractions(
            &input.query,
            terms.iter().map(String::as_str),
            entries.into_iter(),
        )
        .contains(&position)
}

fn reported_or_proposed(query: &str) -> bool {
    static REPORTED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:said|quoted?|told|say|quotes|examples?|hypothetical|proposed|estimate[ds]?|",
            r"budget\w*|forecast\w*|projected|planned|if|could)\b",
            r"|如果|假设|假設|说|說|报价|報價|举例|舉例|預計|预计|预算|預算|估计|估計|估算|假如",
        ))
        .unwrap()
    });
    REPORTED.is_match(query)
}

fn personal_expense(query: &str) -> bool {
    static PERSONAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:i|my|we|our)\b|我").unwrap());
    PERSONAL.is_match(query) && !reported_or_proposed(query)
}

fn retrospective(query: &str) -> bool {
    static PAST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:was|were|did|spent|paid|actual|incurred)\b|实际|實際|已付|已经|已經|花了",
        )
        .unwrap()
    });
    PAST.is_match(query) && !reported_or_proposed(query)
}

pub(super) fn example_only(text: &str) -> bool {
    static EXAMPLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)^(?:(?:if (?:i|we)\b|(?:如果|假如)我)[^.。！？!?\n]*[?？]"#,
            r#"|([^.!?。！？\n"“「\d]{1,64})(?:said|says|说|說)[,，:： ]*["“「][^"”」\n]+["”」][.。]?)$"#,
        )).unwrap()
    });
    static FIRST_PERSON: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:i|we|myself|ourselves)\b|我").unwrap());
    let Some(parts) = EXAMPLE.captures(text.trim()) else {
        return false;
    };
    if super::salience::multiple_prices(text) {
        return false;
    }
    if let Some(speaker) = parts.get(1) {
        return !FIRST_PERSON.is_match(speaker.as_str());
    }
    static CONDITIONAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:would|could|might)\b|会|會|可以|能").unwrap());
    CONDITIONAL.is_match(text) && !dated(text)
}

// Look only for an explicit competing qualifier. A bare category, pronoun,
// correction, mixed statement or reference to the next session is ambiguous.
fn competing_category(text: &str, topics: &HashSet<&str>) -> Option<String> {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:(?:i|we) (?:paid|spent) (?:[a-z]{3} )?\p{Sc}?[\d.,]+(?: [a-z]+)? (?:on|for) ",
            r"([a-z]+) ([a-z]+)(?: on [a-z]+ [0-9]+)?",
            r"|我[们們]?(?:付了?|支付了?|花了)\p{Sc}?[\d.]+元?(?:购买|購買)(\p{Han}{4,})",
            r"|我[们們]?[买買]了(?:[价價]值[\d.]+元的)?(\p{Han}{4,})",
            r"|我[们們]?在(\p{Han}{4,})上花了[\d.]+元)",
            r"(?:[,，] ?[\p{L} #]{1,24}\d+)?[.。]?$",
        ))
        .unwrap()
    });
    // A separate short reference number adds no subject. Retain a message
    // with further prose, another amount, or an explicit cross-reference.
    static REFERENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[\p{L}#]{1,12} *){1,2}\d+[.。]?$").unwrap());
    let text = text.trim();
    let mut sentences = text.split(". ").flat_map(|s| s.split_terminator('。'));
    let sentence = sentences.next()?;
    if sentences.any(|s| !REFERENCE.is_match(s.trim()) || mentions_price(s)) {
        return None;
    }
    let captures = ITEM.captures(sentence.trim())?;
    let (qualifier, category) = if let (Some(a), Some(b)) = (captures.get(1), captures.get(2)) {
        let qualifier = a.as_str().to_ascii_lowercase();
        static MODIFIER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^(?:more|next|last|other|extra|another|additional|same|previous|new|further|prior|remaining|",
                r"first|second|third|fourth|final|each|all|several|some|many|few|both|single|double|",
                r"daily|weekly|monthly|annual|yearly|weekend|weekday|morning|afternoon|evening|night|",
                r"local|nearby|remote|online|indoor|outdoor|shared|joint|individual|private|group|",
                r"regular|standard|basic|advanced|introductory|trial|discounted|optional|required|",
                r"one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|[a-z]+teen|",
                r"twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety|hundred|dozen)$",
            )).unwrap()
        });
        if memstation_store::lexical::is_english_stopword(&qualifier)
            || MODIFIER.is_match(&qualifier)
        {
            return None;
        }
        (qualifier, b.as_str().to_ascii_lowercase())
    } else {
        let item = captures.iter().skip(3).flatten().next()?.as_str();
        // A shared three-character category can create a matching
        // bigram across the item boundary. Require both internal pairs
        // and leave at least two characters for the actual qualifier.
        let mut offsets = item.char_indices().rev().map(|(i, _)| i);
        let last = offsets.next()?;
        let mut at = offsets.next()?;
        if let Some(start) = offsets.next()
            && offsets.nth(1).is_some()
            && topics.contains(&item[at..])
            && topics.contains(&item[start..last])
        {
            at = start;
        }
        let (prefix, suffix) = item.split_at(at);
        static MODIFIER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"[这這那次期笔筆新同再和及的]|^(?:[额額]外|附加|其[他它]|更多|另外|剩[余餘]|",
                r"每[日周週月]|[周週]末|[上下]午|晚上|本地|附近|[线線][上下]|室[内內]|[户戶]外|",
                r"共[用享]|[个個]人|私人|[团團][体體]|常[规規])$",
            ))
            .unwrap()
        });
        if MODIFIER.is_match(prefix) {
            return None;
        }
        (prefix.to_owned(), suffix.to_owned())
    };
    (!extract_query_terms(&qualifier)
        .iter()
        .any(|t| is_subject(t) && topics.contains(t.as_str())))
    .then_some(category)
}

pub(super) fn shared_categories<'a>(
    topics: &HashSet<&str>,
    excluded: impl Iterator<Item = &'a str>,
) -> HashSet<String> {
    excluded
        .filter(|text| states_price(text))
        .filter_map(|text| competing_category(text, topics))
        .flat_map(|category| extract_query_terms(&category))
        .filter(|term| topics.contains(term.as_str()))
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct Entry<'a> {
    pub position: usize,
    pub source: usize,
    pub sequence: i32,
    pub text: &'a str,
}

// Enumerate adjacent qualifiers and categories without introducing related
// words or an external vocabulary. Keep the original category for receipts.
fn adjacent_items(sentence: &str, mut observe: impl FnMut(&str, &str)) {
    let lower = sentence.to_ascii_lowercase();
    let words = lower.split_whitespace();
    for (left, right) in words.clone().zip(words.skip(1)) {
        let right = right.trim_end_matches(|c: char| c.is_ascii_punctuation());
        if left.is_ascii() {
            observe(
                &memstation_store::lexical::normalize_english_token(left),
                right,
            );
        }
    }
    if !sentence.is_ascii() {
        // Match the same unspaced bigrams as the query and item parser.
        let offsets = sentence
            .char_indices()
            .map(|(i, _)| i)
            .chain([sentence.len()]);
        for ((i, j), k) in offsets
            .clone()
            .zip(offsets.clone().skip(2))
            .zip(offsets.skip(4))
        {
            if !sentence[j..k].is_ascii() {
                observe(&sentence[i..j], &sentence[j..k]);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Activities {
    pub direct: HashSet<usize>,
    pub competing: HashSet<usize>,
}

// Two reports must independently use the same specific phrase from the
// question. A category alone, an overlap or a common verb is insufficient.
pub(super) fn activities<'a>(query: &str, entries: impl Iterator<Item = Entry<'a>>) -> Activities {
    use super::salience::activity_statements;
    use memstation_store::lexical::normalize_english_token;
    let mut result = Activities::default();
    if !personal_expense(query) {
        return result;
    }
    let subject = without_date_references(query);
    let terms = extract_query_terms(&subject);
    let topics: HashSet<_> = terms
        .iter()
        .filter(|s| is_subject(s))
        .map(String::as_str)
        .collect();
    let mut pairs = HashMap::new();
    adjacent_items(&subject, |item, category| {
        let key = normalize_english_token(category);
        if topics.contains(item) && topics.contains(key.as_str()) && item != key {
            pairs.insert((item.to_owned(), key), Vec::new());
        }
    });
    if pairs.is_empty() {
        return result;
    }
    let mut charges = Vec::new();
    let mut examples = Vec::new();
    let mut local = HashSet::new();
    for e in entries {
        if mentions_price(e.text) && example_only(e.text) {
            examples.push(e.position);
            continue;
        }
        let hits = extract_query_terms(e.text);
        for term in hits {
            if topics.contains(term.as_str()) {
                local.insert((e.source, term));
            }
        }
        // Paying for an activity does not establish attendance. A
        // separate statement about the event can still corroborate it.
        for statement in activity_statements(e.text).filter(|s| !mentions_price(s)) {
            adjacent_items(statement, |item, category| {
                if topics.contains(item)
                    && let Some(group) =
                        pairs.get_mut(&(item.to_owned(), normalize_english_token(category)))
                {
                    group.push((e.source, e.position));
                }
            });
        }
        if states_price(e.text)
            && let Some(category) = competing_category(e.text, &topics)
        {
            charges.push((e, normalize_english_token(&category)));
        }
    }
    for ((item, category), matches) in pairs {
        if matches.windows(2).any(|m| m[0].0 != m[1].0) {
            result.direct.extend(matches.iter().map(|m| m.1));
            for (entry, other) in &charges {
                if category == *other && !local.contains(&(entry.source, item.clone())) {
                    result.competing.insert(entry.position);
                }
            }
        }
    }
    if !result.direct.is_empty() {
        result.competing.extend(examples);
    }
    result
}

// A price is not evidence of time spent. Only trim an isolated charge
// when two separate conversations report an explicit quantity for the
// requested activity. A local subject mention protects a follow-up.
pub(super) fn duration_distractions<'a>(
    query: &str,
    dimension: &super::measurements::Dimension,
    entries: impl Iterator<Item = Entry<'a>>,
) -> HashSet<usize> {
    let Some(subject) = super::aggregate::duration_subject(&without_date_references(query)) else {
        return HashSet::new();
    };
    let terms = extract_query_terms(&subject);
    let topics: HashSet<_> = terms
        .iter()
        .filter(|s| is_subject(s))
        .map(String::as_str)
        .collect();
    if topics.is_empty() || !personal_expense(query) {
        return HashSet::new();
    }
    let mut reported = HashMap::new();
    let mut independent = false;
    let mut local = HashSet::new();
    let mut prices = Vec::new();
    let mut examples = HashSet::new();
    for e in entries {
        if mentions_price(e.text) && example_only(e.text) {
            examples.insert(e.position);
            continue;
        }
        if extract_query_terms(e.text)
            .iter()
            .any(|t| topics.contains(t.as_str()))
        {
            local.insert(e.source);
            for sentence in super::salience::activity_statements(e.text) {
                if dimension.contains_quantity(sentence) {
                    for term in extract_query_terms(sentence) {
                        if topics.contains(term.as_str()) {
                            independent |= *reported.entry(term).or_insert(e.source) != e.source;
                        }
                    }
                }
            }
        } else if !dimension.contains_quantity(e.text)
            && states_price(e.text)
            && competing_category(e.text, &topics).is_some()
        {
            prices.push((e.source, e.position));
        }
    }
    if !independent {
        return HashSet::new();
    }
    examples.extend(
        prices
            .into_iter()
            .filter_map(|(source, position)| (!local.contains(&source)).then_some(position)),
    );
    examples
}

// A question may say "fencing" where the statements say "fencing classes".
// Only accept the same adjacent phrase from separate conversations. The
// qualifier must itself occur on matching payments in separate conversations.
fn supported_categories<'a>(
    charges: &[(Entry<'_>, &[String])],
    mentions: &[(usize, &str)],
    separate: &'a [(Entry<'_>, String)],
) -> HashSet<&'a str> {
    let mut first = HashMap::new();
    let mut paid = HashSet::new();
    for &(e, hits) in charges {
        for term in hits {
            if *first.entry(term.as_str()).or_insert(e.source) != e.source {
                paid.insert(term.as_str());
            }
        }
    }
    if paid.is_empty() {
        return HashSet::new();
    }
    let possible: HashSet<_> = separate.iter().map(|(_, s)| s.as_str()).collect();
    let mut seen = HashMap::new();
    let mut categories = HashSet::new();
    for &(source, text) in mentions {
        let mut observe = |item: &str, suffix: &str| {
            if let Some(&category) = possible.get(suffix)
                && let Some(&term) = paid.get(item)
                && *seen.entry((term, category)).or_insert(source) != source
            {
                categories.insert(category);
            }
        };
        for sentence in assertions(text) {
            adjacent_items(sentence, &mut observe);
        }
    }
    categories
}

/// Use position IDs for excerpts, independent conversation IDs for whole
/// exchanges. The shared category never confirms a competing item.
#[derive(Default)]
pub(super) struct PaidSubjects {
    first: HashMap<String, usize>,
    repeated: HashSet<String>,
}

impl PaidSubjects {
    fn observe(&mut self, term: &str, key: usize) {
        if *self.first.entry(term.to_owned()).or_insert(key) != key {
            self.repeated.insert(term.to_owned());
        }
    }

    pub(super) fn on_topic(&self, hits: &[String], categories: &HashSet<String>) -> bool {
        hits.iter()
            .any(|term| !categories.contains(term) && self.repeated.contains(term))
    }

    pub(super) fn distinguishes(&self, query: &str, hits: &[String]) -> bool {
        if self.repeated.iter().any(|term| !hits.contains(term)) {
            return true;
        }
        // One payment on each side of a coordinated request can be
        // sufficient. A mixed payment alone cannot stand in for both.
        static JOIN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)\b(?:and|plus)\b|[和与與及、]").unwrap());
        if !JOIN.is_match(query) {
            return false;
        }
        let Some(subject) = cost_subject(&without_date_references(query)) else {
            return false;
        };
        let Some(join) = JOIN.find(&subject) else {
            return false;
        };
        let keys = |s: &str| {
            extract_query_terms(s)
                .into_iter()
                .filter(|term| !hits.contains(term))
                .filter_map(|term| self.first.get(&term).copied())
        };
        let mut left = keys(&subject[..join.start()]);
        let mut right = keys(&subject[join.end()..]);
        let (Some(a), Some(b)) = (left.next(), right.next()) else {
            return false;
        };
        a != b || left.any(|k| k != b) || right.any(|k| k != a)
    }
}

// An item next to a conjunction may be followed by an implicit category.
// Keep it even if its last character also starts a shared category match.
fn listed_item(query: &str, hits: &[String], category: &str) -> bool {
    query
        .match_indices(['和', '与', '與', '及', '、'])
        .any(|(at, join)| {
            let before = query[..at].trim_end();
            let after = query[at + join.len()..].trim_start();
            hits.iter().any(|term| {
                !category.contains(term) && (before.ends_with(term) || after.starts_with(term))
            })
        })
}

// The two characters on either side of a connector may independently
// identify a paid item, even when one statement omits the category.
fn joined_names(query: &str) -> Option<(&str, &str)> {
    let (before, after) = query.split_once(['和', '与', '與', '及', '、'])?;
    let left = before.trim_end();
    let right = after.trim_start();
    let names = (
        &left[left.char_indices().rev().nth(1)?.0..],
        &right[..right.char_indices().nth(2)?.0],
    );
    (names.0 != names.1 && !names.0.is_ascii() && !names.1.is_ascii()).then_some(names)
}

fn better_covered(
    hits: &[String],
    category: &str,
    coverage: &HashMap<String, usize>,
    paired: bool,
) -> bool {
    let width = |term: &str| coverage.get(term).copied().unwrap_or_default();
    if hits.iter().all(|term| width(term) > hits.len()) {
        return true;
    }
    // A bigram spanning the item and category is not itself a second
    // subject. Discount at most one such pair and require every internal
    // category match to have a more specific receipt.
    if !paired || category.is_ascii() || hits.len() < 2 {
        return false;
    }
    let mut boundary = hits.iter().filter(|t| !category.contains(t.as_str()));
    let Some(crossing) = boundary.next() else {
        return false;
    };
    boundary.next().is_none()
        && crossing.chars().count() == 2
        && crossing.chars().nth(1) == category.chars().next()
        && hits
            .iter()
            .all(|term| term == crossing || width(term) >= hits.len())
}

/// Request-local observations about an authorized position. Do not cache
/// visibility, independent support or eligibility to remove a record.
struct Observation<'a> {
    entry: Entry<'a>,
    hits: Vec<String>,
    example: bool,
    stated: bool,
    category: Option<String>,
}

pub(super) struct Payments<'a> {
    topics: HashSet<String>,
    items: Vec<Observation<'a>>,
}

impl<'a> Payments<'a> {
    pub(super) fn new<'t>(
        query: &str,
        topics: impl Iterator<Item = &'t str>,
        entries: impl Iterator<Item = Entry<'a>>,
    ) -> Self {
        let topics: HashSet<_> = topics.filter(|t| is_subject(t)).collect();
        let mut items = Vec::new();
        if personal_expense(query) || retrospective(query) {
            for entry in entries {
                let hits: Vec<_> = extract_query_terms(entry.text)
                    .into_iter()
                    .filter(|t| topics.contains(t.as_str()))
                    .collect();
                let priced = mentions_price(entry.text);
                let example = priced && example_only(entry.text);
                let stated = priced && states_price(entry.text);
                let category = stated
                    .then(|| competing_category(entry.text, &topics))
                    .flatten();
                if example || !hits.is_empty() || category.is_some() {
                    items.push(Observation {
                        entry,
                        hits,
                        example,
                        stated,
                        category,
                    });
                }
            }
        }
        Self {
            topics: topics.into_iter().map(str::to_owned).collect(),
            items,
        }
    }

    pub(super) fn matches(&self, topics: &HashSet<&str>) -> bool {
        let mut terms = topics.iter().copied().filter(|t| is_subject(t));
        terms.clone().count() == self.topics.len() && terms.all(|t| self.topics.contains(t))
    }

    pub(super) fn exclusions(
        &self,
        query: &str,
        visible: impl Fn(usize) -> bool,
    ) -> (HashSet<usize>, PaidSubjects) {
        let personal = personal_expense(query);
        let mut confirmed = PaidSubjects::default();
        let mut supporting = HashSet::new();
        let mut paid = PaidSubjects::default();
        let names = joined_names(query);
        let mut coverage = HashMap::<String, usize>::new();
        let mut local = HashMap::<usize, usize>::new();
        let mut charges = Vec::new();
        let mut competing = Vec::new();
        let mut examples = Vec::new();
        let mut mentions = Vec::new();
        let mut separate = Vec::new();
        for item in &self.items {
            let e = item.entry;
            if !visible(e.position) {
                continue;
            }
            if item.example {
                examples.push(item);
                continue;
            }
            let hits = item.hits.as_slice();
            if hits.is_empty() {
                if let Some(category) = &item.category {
                    separate.push((e, category.clone()));
                }
                continue;
            }
            mentions.push((e.source, e.text));
            let count = hits.len();
            let best = local.entry(e.source).or_default();
            *best = (*best).max(count);
            if !item.stated {
                continue;
            }
            if let Some(category) = item.category.as_deref() {
                competing.push((e, hits, category));
                continue;
            }
            for term in hits {
                confirmed.observe(term, e.source);
            }
            if !supporting.insert((e.source, e.sequence)) {
                continue;
            }
            let key = if personal && names.is_none() {
                e.position
            } else {
                e.source
            };
            for term in hits {
                paid.observe(term, key);
                let best = coverage.entry(term.clone()).or_default();
                *best = (*best).max(count);
            }
            charges.push((e, hits));
        }
        if supporting.len() < 2 {
            return (HashSet::new(), confirmed);
        }
        // The payer may be unspecified. A third-party statement can be a
        // real charge; only a standalone conditional can be omitted then.
        let mut exclude: HashSet<_> = examples
            .into_iter()
            .filter(|item| {
                personal
                    || (item.entry.text.trim().ends_with(['?', '？'])
                        && item.hits.iter().any(|term| paid.repeated.contains(term)))
            })
            .map(|item| item.entry.position)
            .collect();
        if personal && !separate.is_empty() {
            let categories = supported_categories(&charges, &mentions, &separate);
            for (e, category) in &separate {
                if !local.contains_key(&e.source) && categories.contains(category.as_str()) {
                    exclude.insert(e.position);
                }
            }
        }
        let paired = names.is_some_and(|(a, b)| {
            let (Some(left), Some(right)) = (paid.first.get(a), paid.first.get(b)) else {
                return false;
            };
            left != right || paid.repeated.contains(a) || paid.repeated.contains(b)
        });
        for (e, hits, category) in competing {
            if !paired
                && let Some((a, b)) = names
                && let Some((prefix, _)) = e.text.split_once(category)
                && a.chars().chain(b.chars()).any(|c| prefix.contains(c))
            {
                continue;
            }
            if local[&e.source] == hits.len()
                && !listed_item(query, hits, category)
                && better_covered(hits, category, &coverage, paired)
                && extract_query_terms(category)
                    .iter()
                    .any(|t| self.topics.contains(t))
                && paid.distinguishes(query, hits)
            {
                exclude.insert(e.position);
            }
        }
        (exclude, confirmed)
    }
}

fn distractions<'a>(
    query: &str,
    topics: impl Iterator<Item = &'a str>,
    entries: impl Iterator<Item = Entry<'a>>,
) -> HashSet<usize> {
    Payments::new(query, topics, entries)
        .exclusions(query, |_| true)
        .0
}
