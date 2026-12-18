//! Only execute additions and subtractions explicitly selected by the reader.
//! Only events sharing an explicit condition belong to one alternative.
//! Different readings use the same confirmed base without crossing scopes.

mod checks;

use std::collections::BTreeMap;

use serde::Serialize;

use super::{Operation, ReadError, State, amount::Amount};
pub use checks::{Change, Counterexample};

#[derive(Debug, Serialize)]
pub struct Total {
    pub group: String,
    pub total: Option<String>,
    pub alternatives: Vec<Alternative>,
    pub conditional_range: Option<ConditionalRange>,
    pub partial: bool,
    pub lower_bound: bool,
    pub approximate: bool,
}

#[derive(Debug, Serialize)]
pub struct Alternative {
    pub condition: String,
    pub amount: String,
}

#[derive(Debug, Serialize)]
pub struct ConditionalRange {
    pub min: String,
    pub max: String,
}

/// Each condition contributes its net change to the bounds exactly once.
struct Bounds {
    min: Amount,
    max: Amount,
}

impl Bounds {
    fn new(base: Amount) -> Self {
        Self {
            min: base,
            max: base,
        }
    }

    fn include(&mut self, change: Amount) -> Result<(), ReadError> {
        let end = if change < Amount::default() {
            &mut self.min
        } else {
            &mut self.max
        };
        *end = end.apply(change, false)?;
        Ok(())
    }
}

#[derive(Default)]
struct Balance {
    base: Option<Amount>,
    additional: BTreeMap<String, Amount>,
    partial: bool,
    lower_bound: bool,
    approximate: bool,
}

impl Balance {
    fn exact_base(&self) -> Option<Amount> {
        self.base
            .filter(|_| !self.partial && !self.lower_bound && !self.approximate)
    }

    fn conditional_range(&self) -> Result<Option<ConditionalRange>, ReadError> {
        let Some(base) = self.exact_base().filter(|_| !self.additional.is_empty()) else {
            return Ok(None);
        };
        let mut bounds = Bounds::new(base);
        for &change in self.additional.values() {
            bounds.include(change)?;
        }
        Ok(Some(ConditionalRange {
            min: bounds.min.to_string(),
            max: bounds.max.to_string(),
        }))
    }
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

    pub fn finish(self) -> Result<Vec<Total>, ReadError> {
        let mut totals = Vec::new();
        for (group, balance) in self.0 {
            if balance.base.is_none() && balance.additional.is_empty() {
                continue;
            }
            let total = balance.base.map(|n| n.to_string());
            let conditional_range = balance.conditional_range()?;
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
                conditional_range,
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
    pub lowest: Option<Vec<String>>,
    pub highest: Option<Vec<String>>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certified_groups_match_exhaustive_case_analysis() {
        // Three groups, one signed base and two signed adjustments per group.
        // Independently enumerate all four possible condition assignments.
        for code in 0..3_u32.pow(9) {
            let mut digits = code;
            let rows: [[i32; 3]; 3] = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    let v = (digits % 3) as i32 - 1;
                    digits /= 3;
                    v
                })
            });
            let mut sums = Calculation::default();
            for (group, row) in rows.iter().enumerate() {
                for (i, n) in row.iter().enumerate() {
                    let (state, condition) = match (i, n.signum()) {
                        (0, -1) => (State::Refund, None),
                        (0, _) => (State::Add, None),
                        (_, 0) => continue,
                        (_, sign) => (
                            if sign < 0 {
                                State::MaybeRefund
                            } else {
                                State::Maybe
                            },
                            Some(if i == 1 { "first" } else { "second" }),
                        ),
                    };
                    let qty = if *n == 0 {
                        Amount::default()
                    } else {
                        Amount::ONE
                    };
                    sums.post(
                        Operation::Compare,
                        &group.to_string(),
                        state,
                        Some(qty),
                        condition,
                    )
                    .unwrap();
                }
            }
            let extreme = |highest: bool| {
                let values = (0..4).map(|mask| {
                    let totals = rows.map(|[base, a, b]| base + a * (mask & 1) + b * (mask >> 1));
                    let n = if highest {
                        totals.iter().max()
                    } else {
                        totals.iter().min()
                    }
                    .unwrap();
                    totals
                        .iter()
                        .enumerate()
                        .filter(|(_, x)| *x == n)
                        .map(|(i, _)| i.to_string())
                        .collect::<Vec<_>>()
                });
                let possible = values.collect::<Vec<_>>();
                let fixed = possible
                    .iter()
                    .all(|names| *names == possible[0])
                    .then(|| possible[0].clone());
                (fixed, possible)
            };
            let (highest, top) = extreme(true);
            let (lowest, bottom) = extreme(false);
            let analysis = sums.analyze(Operation::Compare).unwrap();
            let actual = analysis.comparison;
            for (high, outcomes) in [(true, top), (false, bottom)] {
                let changes: Vec<_> = analysis
                    .counterexamples
                    .iter()
                    .filter_map(|c| match c {
                        Counterexample::Highest(change) if high => Some(change),
                        Counterexample::Lowest(change) if !high => Some(change),
                        _ => None,
                    })
                    .collect();
                let min = (1usize..4)
                    .filter(|&m| outcomes[m] != outcomes[0])
                    .map(|m| m.count_ones() as usize)
                    .min();
                assert_eq!(changes.len(), usize::from(min.is_some()), "{rows:?}");
                if let Some(change) = changes.first() {
                    let mask = change.conditions.iter().fold(0usize, |bits, key| {
                        bits | match key.as_str() {
                            "first" => 1,
                            "second" => 2,
                            _ => panic!("unexpected condition"),
                        }
                    });
                    assert_eq!(Some(change.conditions.len()), min);
                    assert_ne!(change.before, change.after);
                    assert_eq!(change.before, outcomes[0]);
                    assert_eq!(change.after, outcomes[mask]);
                }
            }
            assert_eq!(
                actual.is_some(),
                highest.is_some() || lowest.is_some(),
                "{rows:?}"
            );
            if let Some(actual) = actual {
                assert_eq!(actual.highest, highest, "{rows:?}");
                assert_eq!(actual.lowest, lowest, "{rows:?}");
            }
            for (item, [base, a, b]) in sums.finish().unwrap().iter().zip(rows) {
                if a == 0 && b == 0 {
                    assert!(item.conditional_range.is_none());
                    continue;
                }
                let all = [base, base + a, base + b, base + a + b];
                let range = item.conditional_range.as_ref().unwrap();
                assert_eq!(range.min, all.iter().min().unwrap().to_string());
                assert_eq!(range.max, all.iter().max().unwrap().to_string());
            }
        }
    }

    #[test]
    fn many_optional_entries_do_not_require_enumerating_subsets() {
        fn scenario(base: &str) -> Calculation {
            let mut sums = Calculation::default();
            for (name, qty) in [("A", "64"), ("B", base)] {
                sums.post(
                    Operation::Compare,
                    name,
                    State::Add,
                    Some(Amount::parse(qty).unwrap()),
                    None,
                )
                .unwrap();
            }
            for i in 0..62 {
                sums.post(
                    Operation::Compare,
                    "B",
                    State::Maybe,
                    Some(Amount::ONE),
                    Some(&format!("case {i}")),
                )
                .unwrap();
            }
            sums
        }

        let sums = scenario("1");
        let analysis = sums.analyze(Operation::Compare).unwrap();
        assert!(analysis.counterexamples.is_empty());
        let comparison = analysis.comparison.unwrap();
        assert_eq!(comparison.highest.unwrap(), ["A"]);
        assert_eq!(comparison.lowest.unwrap(), ["B"]);
        let tie = scenario("2").analyze(Operation::Compare).unwrap();
        assert!(tie.comparison.is_none());
        assert_eq!(tie.counterexamples.len(), 2);
        for witness in tie.counterexamples {
            let (Counterexample::Highest(change) | Counterexample::Lowest(change)) = witness else {
                panic!("expected a rank change")
            };
            assert_eq!(change.conditions.len(), 62);
            assert_eq!(change.after, ["A", "B"]);
        }
        let totals = sums.finish().unwrap();
        let range = totals[1].conditional_range.as_ref().unwrap();
        assert_eq!((range.min.as_str(), range.max.as_str()), ("1", "63"));
    }
}
