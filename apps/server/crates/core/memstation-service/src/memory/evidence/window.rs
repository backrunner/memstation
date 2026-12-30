//! Exact incremental costs for independent segments. Inserting a new row
//! leaves existing conversation numbers stable. Chronological sorting moves
//! the text between numbered slots without changing the total slot costs.

use super::*;
use crate::memory::timeline::{SourceKey, segment_header};

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Injection,
    Evidence,
}

impl Layout {
    pub(super) fn segment(self, doc: &MemoryDocument, (label, content): (String, &str)) -> String {
        match self {
            Self::Injection => format!("[{label}]\n{content}"),
            Self::Evidence => format!("[{label}]\n{}", format_evidence_content(doc, content)),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Usage {
    bytes: usize,
    words: usize,
}

impl Usage {
    /// Every boundary between parts has a newline in the rendered prompt.
    fn add(mut self, text: &str) -> Self {
        self.bytes += text.len();
        self.words += text.split_whitespace().count();
        self
    }
}

pub(super) struct PromptWindow<'a> {
    pub selected: Vec<MemoryDocument>,
    layout: Layout,
    usage: Usage,
    numbered: usize,
    aliases: HashMap<SourceKey<'a>, usize>,
}

impl<'a> PromptWindow<'a> {
    pub fn new(layout: Layout) -> Self {
        Self {
            selected: Vec::new(),
            layout,
            usage: Usage::default().add(MEMORY_HEADER).add(MEMORY_FOOTER),
            numbered: 0,
            aliases: HashMap::new(),
        }
    }

    pub fn try_push(&mut self, doc: &'a MemoryDocument, bytes: usize, tokens: usize) -> bool {
        let source = source_key(doc);
        let number = (!doc.conversation_id.is_empty()).then(|| {
            self.aliases
                .get(&source)
                .copied()
                .unwrap_or(self.aliases.len() + 1)
        });
        // A shared boundary requires a previous record in the exact same
        // revision. No other conversation's price can change on insertion.
        let might_overlap = source.revision.is_some_and(|n| n > 0)
            && self.aliases.contains_key(&source)
            && (doc.metadata.contains_key("overlap_prefix")
                || doc.metadata.contains_key("overlap_suffix"));
        let independent = doc.memory_type == MemoryType::Segment && !might_overlap;
        let usage = if independent {
            if doc.content.trim().len() > bytes.saturating_sub(self.usage.bytes) {
                return false;
            }
            let start = doc.metadata.get("start_sequence").and_then(Value::as_i64);
            let label = segment_header(doc, number, start);
            let body = self.layout.segment(doc, (label, doc.content.trim()));
            let mut row = String::new();
            if self.numbered == 0 {
                row.push_str(MEMORIES_TITLE);
            }
            write_numbered_memory(&mut row, self.numbered + 1, &body);
            self.usage.add(&row)
        } else {
            // An overlap can also change the next segment. Recompute using
            // the complete renderer for these and the typed sections.
            self.selected.push(doc.clone());
            let text = match self.layout {
                Layout::Injection => build_injection_system_prompt(&self.selected),
                Layout::Evidence => build_evidence_system_prompt(&self.selected),
            };
            Usage::default().add(&text)
        };
        if usage.bytes > bytes || (tokens > 0 && estimate_tokens(usage.bytes, usage.words) > tokens)
        {
            if !independent {
                self.selected.pop();
            }
            return false;
        }
        if independent {
            self.selected.push(doc.clone());
        }
        self.usage = usage;
        if let Some(n) = number {
            self.aliases.insert(source, n);
        }
        if matches!(doc.memory_type, MemoryType::Summary | MemoryType::Segment) {
            self.numbered += 1;
        }
        true
    }
}
