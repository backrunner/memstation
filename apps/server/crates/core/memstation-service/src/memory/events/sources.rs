//! The trusted caller supplies the byte spans of user messages from its
//! authorized rendering pass. Never discover a new source by parsing labels
//! in model output or by scanning untrusted memory text for role headers.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use super::ReadError;
use super::{Basis, Operation, amount::Amount};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    User,
}

/// Half-open UTF-8 byte offsets into the exact, frozen context. Positions
/// are one-based within a request-local conversation. Only user turns qualify.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VisibleTurn {
    pub source: String,
    pub position: u32,
    pub role: Speaker,
    pub at: Option<DateTime<FixedOffset>>,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Serialize)]
pub struct Citation {
    pub source: String,
    pub position: u32,
    pub at: Option<DateTime<FixedOffset>>,
    pub start: usize,
    pub end: usize,
}

impl Citation {
    pub(super) fn check_older(&self, old: &Self) -> Result<(), ReadError> {
        if self.source == old.source && (self.position, self.start) <= (old.position, old.start)
            || self.at.zip(old.at).is_some_and(|(new, prior)| new < prior)
            || self.source != old.source
                && self.at.zip(old.at).is_none_or(|(new, prior)| new <= prior)
        {
            return Err(ReadError::Order);
        }
        Ok(())
    }
}

pub(super) struct Sources<'a> {
    context: &'a str,
    index: BTreeMap<&'a str, Vec<&'a VisibleTurn>>,
}

impl<'a> Sources<'a> {
    pub fn new(context: &'a str, turns: &'a [VisibleTurn]) -> Result<Self, ReadError> {
        if turns.len() > 4096 || context.len() > 1_048_576 {
            return Err(ReadError::Limit);
        }
        let mut index: BTreeMap<&str, Vec<&VisibleTurn>> = BTreeMap::new();
        let mut keys = BTreeSet::new();
        let mut ranges = Ranges::default();
        for turn in turns {
            let valid_label = turn.source.strip_prefix('C').is_some_and(|n| {
                !n.starts_with('0')
                    && n.bytes().all(|b| b.is_ascii_digit())
                    && n.parse::<u32>().is_ok()
            });
            if !valid_label
                || turn.position == 0
                || !keys.insert((&turn.source, turn.position))
                || context
                    .get(turn.start..turn.end)
                    .is_none_or(|text| text.trim().is_empty())
                || !valid_prefix(&context[..turn.start], turn)
                || (turn.end != context.len() && !context[turn.end..].starts_with('\n'))
                || !ranges.insert(turn.start, turn.end)
            {
                return Err(ReadError::Manifest);
            }
            index.entry(&turn.source).or_default().push(turn);
        }
        Ok(Self { context, index })
    }

    pub fn cite(
        &self,
        id: &str,
        position: Option<u32>,
        quote: &str,
        used: &mut Ranges,
    ) -> Result<Citation, ReadError> {
        if quote.trim().is_empty() || quote.len() > 1024 {
            return Err(ReadError::Citation);
        }
        let mut found = None;
        for turn in self.index.get(id).ok_or(ReadError::Citation)? {
            if position.is_some_and(|p| p != turn.position) {
                continue;
            }
            let text = &self.context[turn.start..turn.end];
            let Some(offset) = text.find(quote) else {
                continue;
            };
            // rfind also catches overlapping matches such as "aaa" in "aaaa".
            if found.is_some() || text.rfind(quote) != Some(offset) {
                return Err(ReadError::Ambiguous);
            }
            let start = turn.start + offset;
            found = Some(Citation {
                source: id.to_owned(),
                position: turn.position,
                at: turn.at,
                start,
                end: start + quote.len(),
            });
        }
        let citation = found.ok_or(ReadError::Citation)?;
        if !used.insert(citation.start, citation.end) {
            return Err(ReadError::Overlap);
        }
        Ok(citation)
    }

    pub fn basis(
        &self,
        amount: Amount,
        citation: &Citation,
        op: Operation,
        implicit: bool,
    ) -> Result<Basis, ReadError> {
        // A coincidental number in the quote does not turn a declared
        // inference into an explicit measurement.
        if implicit {
            Ok(Basis::Interpreted)
        } else if amount.literal_in(self.context, citation.start, citation.end) {
            Ok(Basis::Digits)
        } else if amount.word_in(self.context, citation.start, citation.end) {
            Ok(Basis::NumberWord)
        } else if op == Operation::Count && amount == Amount::ONE {
            Ok(Basis::Occurrence)
        } else {
            Err(ReadError::Unstated)
        }
    }
}

/// Check only the role prefix at an independently mapped message boundary.
fn valid_prefix(context: &str, turn: &VisibleTurn) -> bool {
    let prefix = context.rsplit('\n').next().unwrap_or_default();
    if prefix == "user: " {
        return true;
    }
    let Some(line) = prefix.strip_suffix(" user: ") else {
        return false;
    };
    let (number, participant) = line
        .split_once(' ')
        .map_or((line, None), |(n, s)| (n, Some(s)));
    number == turn.position.to_string()
        && participant.is_none_or(|p| {
            p.strip_prefix(&turn.source)
                .and_then(|s| s.strip_prefix("-P"))
                .is_some_and(|n| {
                    n.bytes().all(|b| b.is_ascii_digit())
                        && !n.starts_with('0')
                        && n.parse::<u32>().is_ok()
                })
        })
}

/// Keep ranges disjoint so a quote cannot be reused as both a contribution
/// and a superseded observation, even when quoted at a different length.
#[derive(Default)]
pub(super) struct Ranges(BTreeMap<usize, usize>);
impl Ranges {
    fn insert(&mut self, start: usize, end: usize) -> bool {
        if self
            .0
            .range(..end)
            .next_back()
            .is_some_and(|(_, prior_end)| *prior_end > start)
        {
            return false;
        }
        self.0.insert(start, end);
        true
    }
}
