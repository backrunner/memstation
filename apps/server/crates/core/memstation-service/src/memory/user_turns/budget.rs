//! Estimate the extra room required by supported user messages.
//! The final renderer still enforces both limits with the assigned labels.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset};
use memstation_domain::MemoryDocument;

use super::{
    HEADER, MEMORY_READING_GUIDANCE, SourceKey, Space, conversation_numbers, message_time,
    session_time, source_key, stamp,
};

impl Space {
    fn add(&mut self, s: &str) {
        self.bytes += s.len();
        self.words += s.split_whitespace().count();
    }

    fn tokens(self) -> usize {
        self.bytes.div_ceil(4).max(2 * self.words)
    }
}

pub(in crate::memory) struct QuoteBudget<'a> {
    primary: usize,
    total: Space,
    labels: HashMap<SourceKey<'a>, usize>,
    additional: HashSet<usize>,
    groups: HashSet<(usize, DateTime<FixedOffset>, FixedOffset)>,
}

impl<'a> QuoteBudget<'a> {
    pub(in crate::memory) fn new(primary: &str, head: &'a [MemoryDocument]) -> Self {
        let mut total = Space::default();
        total.add(primary);
        let primary = total.tokens();
        total.add("\n");
        total.add(MEMORY_READING_GUIDANCE);
        total.add(HEADER);
        Self {
            primary,
            total,
            labels: conversation_numbers(head),
            additional: HashSet::new(),
            groups: HashSet::new(),
        }
    }

    pub(in crate::memory) fn push(
        &mut self,
        doc: &MemoryDocument,
        source: usize,
        sequence: i32,
        text: &str,
    ) {
        let time = message_time(doc, sequence).unwrap_or_else(|| session_time(doc));
        if self.groups.insert((source, time, *time.offset())) {
            // Full records already have labels. For the others, charge
            // at least the consecutive labels after them. A second day
            // needs another stamp but does not consume a new source ID.
            let number = match self.labels.get(&source_key(doc)) {
                Some(n) => *n,
                None if self.additional.insert(source) => self.labels.len() + self.additional.len(),
                None => self.labels.len() + 1,
            };
            self.total.add(&stamp(time));
            self.total.add(&format!(" C{number}\n"));
        }
        self.total.add(&format!("{sequence} user: "));
        self.total.add(text);
        self.total.add("\n");
    }

    pub(in crate::memory) fn primary_limit(&self, budget: usize) -> Option<usize> {
        let required = self.total.tokens();
        if self.groups.is_empty() || required <= budget {
            return None;
        }
        Some(self.primary.saturating_sub(required - budget))
    }
}
