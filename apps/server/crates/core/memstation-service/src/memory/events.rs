//! Source-bound execution of single-response event readings.
//!
//! The caller freezes an already authorized context and its user-turn map.
//! Attribution, identity, temporal scope and unit equivalence are model
//! judgments. This module can check references and execute the selected
//! arithmetic. It never writes facts or treats a reader claim as authority.

mod amount;
mod dates;
mod sources;
mod totals;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use super::aggregate::Operation;
pub use dates::{Kind, Period, Placement};
pub use sources::{Citation, Speaker, VisibleTurn};
pub use totals::{Alternative, Change, Comparison, ConditionalRange, Counterexample, Total};

use amount::Amount;
use sources::{Ranges, Sources};
use totals::Calculation;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReadError {
    #[error("input or response exceeds the event reader limits")]
    Limit,
    #[error("invalid user-turn source map")]
    Manifest,
    #[error("question is outside the calculation route")]
    Operation,
    #[error("invalid event reading")]
    Format,
    #[error("citation is not a visible user quote")]
    Citation,
    #[error("citation matches more than one span")]
    Ambiguous,
    #[error("citation overlaps a previously used span")]
    Overlap,
    #[error("correction predates its replaced observation")]
    Order,
    #[error("invalid quantity for this decision")]
    Quantity,
    #[error("unsupported, inexact or ungrounded unit conversion")]
    Unit,
    #[error("invalid event date or interval")]
    Date,
    #[error("a definite operand lies outside or straddles the reporting window")]
    Window,
    #[error("amount is absent from quote and not marked implicit")]
    Unstated,
    #[error("invalid comparison group")]
    Group,
    #[error("missing explanation or inapplicable condition")]
    Explanation,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Add,
    Refund,
    Maybe,
    MaybeRefund,
    Minimum,
    Estimate,
    Planned,
    Cancelled,
    Outside,
    OtherActor,
    OtherUnit,
    Context,
    Unknown,
}
impl State {
    fn contributes(self) -> bool {
        matches!(
            self,
            Self::Add
                | Self::Refund
                | Self::Maybe
                | Self::MaybeRefund
                | Self::Minimum
                | Self::Estimate
        )
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    Same,
    Replaces,
    Part,
    Conflict,
    Context,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    Digits,
    NumberWord,
    Occurrence,
    Interpreted,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SupportingClaim {
    relation: Relation,
    source: String,
    position: Option<u32>,
    quote: String,
    who: Option<String>,
    what: Option<String>,
    when: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    #[serde(default)]
    links: Vec<SupportingClaim>,
    position: Option<u32>,
    from_unit: Option<String>,
    condition: Option<String>,
    who: String,
    what: String,
    when: String,
    state: State,
    qty: Option<String>,
    #[serde(default)]
    implicit: bool,
    #[serde(default)]
    group: String,
    source: String,
    quote: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reading {
    unit: String,
    events: Vec<Selection>,
    note: String,
}

#[derive(Debug, Serialize)]
pub struct Link {
    pub who: Option<String>,
    pub what: Option<String>,
    pub when: Option<String>,
    pub relation: Relation,
    pub source: Citation,
}

#[derive(Debug, Serialize)]
pub struct Measurement {
    pub unit: String,
    pub qty: String,
}

#[derive(Debug, Serialize)]
pub struct Decision {
    pub condition: Option<String>,
    pub basis: Option<Basis>,
    pub conversion: Option<Measurement>,
    pub who: String,
    pub what: String,
    pub when: String,
    pub placement: Placement,
    pub state: State,
    pub qty: Option<String>,
    pub literal: Option<bool>,
    pub group: String,
    pub source: Citation,
    pub links: Vec<Link>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub operation: Operation,
    pub window: Option<Period>,
    pub unit: String,
    pub events: Vec<Decision>,
    pub totals: Vec<Total>,
    pub comparison: Option<Comparison>,
    pub counterexamples: Vec<Counterexample>,
    pub note: String,
    pub answer: String,
}

pub struct EventReader<'a> {
    operation: Option<Operation>,
    window: Option<Period>,
    sources: Sources<'a>,
}

fn label(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 256 && !text.chars().any(char::is_control)
}

impl<'a> EventReader<'a> {
    pub fn new(
        question: &str,
        date: chrono::NaiveDate,
        context: &'a str,
        turns: &'a [VisibleTurn],
    ) -> Result<Self, ReadError> {
        if question.trim().is_empty() || question.len() > 16_384 {
            return Err(ReadError::Format);
        }
        Ok(Self {
            operation: super::aggregate::operation(question),
            window: Period::for_question(question, date),
            sources: Sources::new(context, turns)?,
        })
    }

    /// Select the same operation as the existing gateway. No access to
    /// dataset identifiers, labels or past outcomes is needed for routing.
    pub fn operation(&self) -> Option<Operation> {
        self.operation
    }

    pub fn window(&self) -> Option<Period> {
        self.window
    }

    // A support span can belong to only one decision and never carry a
    // separate quantity. Do not copy missing claims from the parent.
    fn link(
        &self,
        claim: SupportingClaim,
        current: &Citation,
        used: &mut Ranges,
    ) -> Result<Link, ReadError> {
        let SupportingClaim {
            relation,
            source,
            position,
            quote,
            who,
            what,
            when,
        } = claim;
        if [who.as_deref(), what.as_deref()]
            .into_iter()
            .flatten()
            .any(|v| !label(v))
        {
            return Err(ReadError::Format);
        }
        if let Some(at) = &when {
            dates::placement(at, self.window, State::Unknown)?;
        }
        let source = self.sources.cite(&source, position, &quote, used)?;
        if relation == Relation::Replaces {
            current.check_older(&source)?;
        }
        Ok(Link {
            relation,
            source,
            who,
            what,
            when,
        })
    }

    /// Consume exactly one generation. No repairs, retries or inferred facts.
    pub fn resolve(&self, response: &str) -> Result<Report, ReadError> {
        let operation = self.operation.ok_or(ReadError::Operation)?;
        if response.len() > 65_536 {
            return Err(ReadError::Limit);
        }
        let Reading { unit, events, note } =
            serde_json::from_str(response).map_err(|_| ReadError::Format)?;
        if !label(&unit) || note.len() > 4096 {
            return Err(ReadError::Format);
        }
        // The budget covers all mentions, including those nested under a
        // decision. The response byte limit bounds this sum as well.
        if events
            .iter()
            .map(|event| 1 + event.links.len())
            .sum::<usize>()
            > 64
        {
            return Err(ReadError::Limit);
        }
        let mut used = Ranges::default();
        let mut sums = Calculation::default();
        let mut decisions = Vec::with_capacity(events.len());
        for event in events {
            let Selection {
                links,
                position,
                from_unit,
                condition,
                who,
                what,
                when,
                state,
                qty,
                implicit,
                group,
                source: label_id,
                quote,
            } = event;
            if ![&who, &what, &when].into_iter().all(|s| label(s)) {
                return Err(ReadError::Format);
            }
            let source = self.sources.cite(&label_id, position, &quote, &mut used)?;
            let links = links
                .into_iter()
                .map(|claim| self.link(claim, &source, &mut used))
                .collect::<Result<Vec<_>, _>>()?;
            if state.contributes() != qty.is_some() || (implicit && qty.is_none()) {
                return Err(ReadError::Quantity);
            }
            let amount = qty.as_deref().map(Amount::parse).transpose()?;
            let placement = dates::placement(&when, self.window, state)?;
            let basis = amount
                .map(|n| self.sources.basis(n, &source, operation, implicit))
                .transpose()?;
            let (amount, conversion) = if let Some(from) = from_unit {
                if operation == Operation::Count
                    || implicit
                    || !matches!(basis, Some(Basis::Digits | Basis::NumberWord))
                {
                    return Err(ReadError::Unit);
                }
                let value = amount.ok_or(ReadError::Unit)?.convert(&from, &unit)?;
                (
                    Some(value),
                    Some(Measurement {
                        unit: from,
                        qty: qty.ok_or(ReadError::Unit)?,
                    }),
                )
            } else {
                (amount, None)
            };
            sums.post(operation, &group, state, amount, condition.as_deref())?;
            decisions.push(Decision {
                links,
                condition,
                who,
                what,
                when,
                placement,
                state,
                qty: amount.map(|n| n.to_string()),
                conversion,
                literal: basis.map(|b| b == Basis::Digits),
                basis,
                group,
                source,
            });
        }
        let analysis = sums.analyze(operation)?;
        let totals = sums.finish()?;
        let answer = totals::render(&totals, &unit, &note)?;
        Ok(Report {
            operation,
            window: self.window,
            unit,
            events: decisions,
            totals,
            comparison: analysis.comparison,
            counterexamples: analysis.counterexamples,
            note,
            answer,
        })
    }
}
