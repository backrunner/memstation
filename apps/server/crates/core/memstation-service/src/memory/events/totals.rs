//! Only execute additions and subtractions explicitly selected by the reader.
//! Only events sharing an explicit condition belong to one alternative.
//! Different readings use the same confirmed base without crossing scopes.

use std::collections::BTreeMap;

use serde::Serialize;

use super::{Operation, ReadError, State, amount::Amount};

#[derive(Debug, Serialize)]
pub struct Total {
    pub group: String,
    pub total: Option<String>,
    pub alternatives: Vec<Alternative>,
    pub partial: bool,
    pub lower_bound: bool,
    pub approximate: bool,
}

#[derive(Debug, Serialize)]
pub struct Alternative {
    pub condition: String,
    pub amount: String,
}

#[derive(Default)]
struct Balance {
    base: Option<Amount>,
    additional: BTreeMap<String, Amount>,
    partial: bool,
    lower_bound: bool,
    approximate: bool,
}

#[derive(Default)]
pub(super) struct Calculation(BTreeMap<String, Balance>);

impl Calculation {
    pub fn post(
        &mut self,
        op: Operation,
        group: &str,
        state: State,
        qty: Option<Amount>,
        condition: Option<&str>,
    ) -> Result<(), ReadError> {
        if matches!(state, State::Maybe | State::MaybeRefund) != condition.is_some()
            || condition.is_some_and(|s| !super::label(s) || s != s.trim())
        {
            return Err(ReadError::Explanation);
        }
        if group.len() > 64
            || group != group.trim()
            || group.contains(['[', ']', ':'])
            || group.chars().any(char::is_control)
            || (op != Operation::Compare && !group.is_empty())
            || (op == Operation::Compare
                && group.is_empty()
                && (qty.is_some() || state == State::Unknown))
        {
            return Err(ReadError::Group);
        }
        if state == State::Unknown {
            self.0.entry(group.into()).or_default().partial = true;
        }
        let Some(n) = qty else {
            return Ok(());
        };
        let minus = matches!(state, State::Refund | State::MaybeRefund);
        if op == Operation::Count && (!n.integer() || minus) {
            return Err(ReadError::Quantity);
        }
        let balance = self.0.entry(group.into()).or_default();
        balance.lower_bound |= state == State::Minimum;
        balance.approximate |= state == State::Estimate;
        let subtotal = if let Some(key) = condition {
            balance.additional.entry(key.to_owned()).or_default()
        } else {
            balance.base.get_or_insert_default()
        };
        *subtotal = subtotal.apply(n, minus)?;
        Ok(())
    }

    /// Only rank complete, exact amounts. Do not collapse a tie to one name.
    pub fn compare(&self) -> Option<Comparison> {
        if self.0.len() < 2
            || self.0.values().any(|x| {
                x.base.is_none()
                    || x.partial
                    || x.lower_bound
                    || x.approximate
                    || !x.additional.is_empty()
            })
        {
            return None;
        }
        let amounts = self.0.values().filter_map(|b| b.base);
        let lowest = amounts.clone().min()?;
        let highest = amounts.max()?;
        let groups = |n| {
            self.0
                .iter()
                .filter(|(_, b)| b.base == Some(n))
                .map(|(k, _)| k.clone())
                .collect()
        };
        Some(Comparison {
            lowest: groups(lowest),
            highest: groups(highest),
        })
    }

    pub fn finish(self) -> Result<Vec<Total>, ReadError> {
        let mut totals = Vec::new();
        for (group, balance) in self.0 {
            if balance.base.is_none() && balance.additional.is_empty() {
                continue;
            }
            let total = balance.base.map(|n| n.to_string());
            let mut alternatives = Vec::new();
            for (condition, n) in balance.additional {
                let amount = balance
                    .base
                    .unwrap_or_default()
                    .apply(n, false)?
                    .to_string();
                alternatives.push(Alternative { condition, amount });
            }
            totals.push(Total {
                group,
                total,
                alternatives,
                partial: balance.partial,
                lower_bound: balance.lower_bound,
                approximate: balance.approximate,
            });
        }
        Ok(totals)
    }
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    pub lowest: Vec<String>,
    pub highest: Vec<String>,
}

/// Render numeric results separately from the reader's explanation. No
/// reader-supplied value can replace a computed subtotal. The explanation
/// is retained verbatim for the judge and kept separate for auditing.
pub(super) fn render(totals: &[Total], unit: &str, note: &str) -> Result<String, ReadError> {
    if (totals.is_empty() || totals.iter().any(|t| t.partial)) && note.trim().is_empty() {
        return Err(ReadError::Explanation);
    }
    let mut lines = Vec::new();
    for item in totals {
        let marker = match (item.lower_bound, item.approximate) {
            (true, true) => "≥≈",
            (true, false) => "≥",
            (false, true) => "≈",
            _ => "",
        };
        let render_value = |value: &str, prefix: &str| {
            let partial = if item.partial { " …" } else { "" };
            let value = format!("{marker}{value} {unit}{partial}");
            [item.group.as_str(), prefix, &value]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        };
        if let Some(value) = &item.total {
            lines.push(render_value(value, ""));
        }
        for alternative in &item.alternatives {
            lines.push(render_value(&alternative.amount, &alternative.condition));
        }
    }
    if !note.trim().is_empty() {
        lines.push(note.to_owned());
    }
    Ok(lines.join("\n"))
}
