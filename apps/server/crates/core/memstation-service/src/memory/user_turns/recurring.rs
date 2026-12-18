//! Prioritize an original activity report when the same object is
//! attested by a different conversation. This is a relevance cue only.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use chrono::{DateTime, FixedOffset};
use regex::Regex;

use super::{
    ConversationTurns, Displacement, Quote, References, Selection, Space, Turn,
    extract_query_terms, message_time, promotions, session_time, source_key,
    without_date_references,
};
use crate::memory::calendar::has_time_reference;
use crate::memory::salience::{
    Report, activity_statements, mentions_price, states_choice, states_constraint, states_context,
};

// Honor the object of an activity-count question. Never use the
// generic category in isolation when the question contains a qualifier.
fn subject(query: &str, dates: &References) -> Option<Vec<String>> {
    static OBJECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\bhow\s+many\s+([a-z]+(?:\s+[a-z]+){0,3}?)\s+(?:did|have|had)\s+(?:i|we)\s+",
            r"(?:attend(?:ed)?|tak(?:e|en)|go\s+on|gone\s+on|join(?:ed)?|visit(?:ed)?|watch(?:ed)?|",
            r"play(?:ed)?|completed?|finish(?:ed)?|run|ran|host(?:ed)?|perform(?:ed)?|participated?\s+in)\b",
            r"|我[们們]?\s*(?:一共|总共|總共|已经|已經)?(?:参加|參加|参与|參與|出席|做完|跑完|完成|练习|練習|上|看|去|打|玩)[了过過]",
            r"(?:多少|几|幾)[场場次趟个個项項]([\p{Han}]{2,10})(?:[？?。]|$)"
        ))
        .unwrap()
    });
    static MIXED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:or|and|times?|types?|different|kinds?)\b|或|和|以及").unwrap()
    });
    if !dates.has_period() && has_time_reference(query) {
        return None;
    }
    let plain = without_date_references(query);
    let matched = OBJECT.captures(&plain)?;
    let phrase = matched.get(1).or_else(|| matched.get(2))?.as_str();
    if MIXED.is_match(phrase) || MIXED.is_match(&plain[matched.get(0)?.end()..]) {
        return None;
    }
    if matched.get(2).is_some() {
        let name = [
            "活动", "活動", "比赛", "比賽", "训练", "訓練", "课程", "課程", "培训", "培訓", "讲座",
            "講座",
        ]
        .iter()
        .find_map(|head| phrase.strip_suffix(head))
        .unwrap_or(phrase);
        if name.chars().count() < 2 {
            return None;
        }
        return Some(vec![name.into()]);
    }
    let name = phrase
        .rsplit_once(' ')
        .and_then(|(modifier, head)| {
            matches!(
                head.to_ascii_lowercase().as_str(),
                "activities"
                    | "events"
                    | "classes"
                    | "courses"
                    | "sessions"
                    | "workshops"
                    | "lessons"
                    | "trips"
                    | "outings"
                    | "practices"
            )
            .then_some(modifier)
        })
        .unwrap_or(phrase);
    let terms = extract_query_terms(name);
    (!terms.is_empty()).then_some(terms)
}

fn matches(text: &str, terms: &[String], dates: &References, time: DateTime<FixedOffset>) -> bool {
    // Give the cue only to first-person activity statements. A separate
    // monetary clause remains in the original.
    static ACTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^\s*(?:(?:i|we)(?:['’]ve| have)?(?: (?:just|also|actually|already|recently|finally)){0,2} ",
            r"(?:went|took|ran|joined|played|attended|completed|finished|participated|visited|watched|saw|performed|traveled|travelled|rode|read|hosted|made|won|did|worked|walked|practiced|practised)\b",
            r"|我[们們]?(?:刚刚?|已经|已經|最近|昨天|今天)?(?:参加|參加|参与|參與|完成|玩|去|看|跑完|做完|走完|出席|上|打|参观|參觀|骑|騎|练习|練習)[过過了])"
        ))
        .unwrap()
    });
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)[，,；;]|\b(?:and|but|while|for|about|before|after|instead|to (?:buy|book|reserve|plan|pick up))\b|并|並|还|還|以及|而且").unwrap()
    });
    activity_statements(text).any(|s| {
        let Some(action) = ACTION.find(s) else {
            return false;
        };
        let rest = &s[action.end()..];
        let object = &rest[..END.find(rest).map_or(rest.len(), |m| m.start())];
        if mentions_price(object) {
            return false;
        }
        let hits = extract_query_terms(object);
        terms.iter().all(|t| {
            if t.is_ascii() {
                hits.contains(t)
            } else {
                object.contains(t.as_str())
            }
        }) && dates.supports_report(text, &s[..action.end() + object.len()], time)
    })
}

pub(super) fn support(
    query: &str,
    dates: &References,
    quotes: &[Quote<'_>],
    direct: &mut HashSet<usize>,
) {
    let Some(terms) = subject(query, dates) else {
        return;
    };
    let mut reports = HashMap::<_, Vec<_>>::new();
    for (pos, q) in quotes.iter().enumerate() {
        let key = source_key(q.doc);
        if key.generation.trim().is_empty()
            || key.revision.is_none_or(|r| r <= 0)
            || q.doc.metadata.contains_key("message_speakers")
        {
            continue;
        }
        let text = &q.text["user: ".len()..];
        let time = message_time(q.doc, q.sequence).unwrap_or_else(|| session_time(q.doc));
        if matches(text, &terms, dates, time) {
            reports
                .entry((key.generation, key.partition))
                .or_default()
                .push((key.conversation, pos));
        }
    }
    for group in reports.values() {
        if group.iter().any(|e| e.0 != group[0].0) {
            direct.extend(group.iter().map(|e| e.1));
        }
    }
}

fn lookup(turn: &Turn<'_>) -> bool {
    static LOOKUP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^\s*(?:(?:can|could|would) you\b|(?:请|請|可否|可以|能否|能不能|能)[帮幫])",
        )
        .unwrap()
    });
    let text = &turn.quote["user: ".len()..];
    turn.signals.speaker.is_none()
        && !turn.doc.metadata.contains_key("message_speakers")
        && matches!(turn.signals.report, Report::Absent)
        && LOOKUP.is_match(text)
        && text.contains(['?', '？'])
        && !text.contains(['"', '“', '”', '「', '」', '‘'])
        && !mentions_price(text)
        && !states_choice(text)
        && !states_context(text)
        && !states_constraint(text)
}

pub(super) fn allocate<'a>(
    groups: &mut Vec<ConversationTurns<'a>>,
    turns: &[Turn<'a>],
    numbers: &[usize],
    required: &Selection,
    repeated: &HashSet<usize>,
    space: Space,
) -> Option<Displacement> {
    let mut offers = turns
        .iter()
        .filter(|t| repeated.contains(&t.position))
        .peekable();
    let scope = source_key(offers.peek()?.doc);
    let (positions, sources): (Vec<_>, HashSet<_>) = offers.map(|t| (t.position, t.source)).unzip();
    let mut keep = required.visible.clone();
    let mut shown = groups
        .iter()
        .flat_map(|g| g.turns.iter().map(|(t, _)| t))
        .collect::<Vec<_>>();
    shown.sort_by_key(|t| (t.rank, t.position));
    let mut covered = HashSet::<usize>::new();
    for t in shown {
        // Keep questions in the reporting conversation and the first
        // lookup for each query term. Only a repeated lookup may yield.
        let terms = &t.signals.hits;
        let key = source_key(t.doc);
        if sources.contains(&t.source)
            || terms.is_empty()
            || !lookup(t)
            || key.partition != scope.partition
            || key.generation != scope.generation
            || key.revision.is_none_or(|r| r <= 0)
        {
            keep.push(t.position);
        } else if terms.iter().any(|id| !covered.contains(id)) {
            covered.extend(terms.iter().copied());
            keep.push(t.position);
        }
    }
    let required = Selection::from_positions(keep);
    // Use the space already occupied by the excerpt lines. A shorter
    // replacement must not admit a new unrelated invoice.
    let before = promotions::text_space(groups);
    let space = Space {
        bytes: space.bytes.min(before.bytes),
        words: space.words.min(before.words),
    };
    promotions::complete(groups, turns, space, numbers, &required, &positions)
}
