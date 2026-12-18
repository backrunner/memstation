//! Show which recorded conditions can change a result. Conditions with
//! different names are independently switchable for this calculation only.

use std::collections::BTreeSet;

use serde::Serialize;

use super::{Amount, Balance, Calculation, Comparison, Operation, ReadError};

#[derive(Debug, Serialize)]
pub struct Change<T> {
    pub conditions: Vec<String>,
    pub before: T,
    pub after: T,
}

/// One smallest set of switches for each result that can change relative to
/// the unconditional base. An empty list alone does not establish certainty.
#[derive(Debug, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Counterexample {
    Total(Change<String>),
    Highest(Change<Vec<String>>),
    Lowest(Change<Vec<String>>),
}

#[derive(Default)]
pub(in crate::memory::events) struct Analysis {
    pub comparison: Option<Comparison>,
    pub counterexamples: Vec<Counterexample>,
}

struct Group<'a> {
    name: &'a str,
    base: Amount,
    balance: &'a Balance,
}

impl Group<'_> {
    fn change(&self, condition: &str) -> Amount {
        self.balance
            .additional
            .get(condition)
            .copied()
            .unwrap_or_default()
    }

    fn with(&self, conditions: &[&str]) -> Result<Amount, ReadError> {
        conditions
            .iter()
            .try_fold(self.base, |total, key| total.apply(self.change(key), false))
    }
}

impl Calculation {
    pub fn analyze(&self, operation: Operation) -> Result<Analysis, ReadError> {
        let mut result = Analysis::default();
        if operation != Operation::Compare {
            if let Some(balance) = self.0.get("")
                && let Some(base) = balance.exact_base()
                && let Some((key, &change)) = balance
                    .additional
                    .iter()
                    .find(|(_, n)| **n != Amount::default())
            {
                result.counterexamples.push(Counterexample::Total(Change {
                    conditions: vec![key.clone()],
                    before: base.to_string(),
                    after: base.apply(change, false)?.to_string(),
                }));
            }
            return Ok(result);
        }
        if self.0.len() < 2 {
            return Ok(result);
        }
        let mut groups = Vec::with_capacity(self.0.len());
        let mut conditions = BTreeSet::new();
        for (name, balance) in &self.0 {
            let Some(base) = balance.exact_base() else {
                return Ok(result);
            };
            groups.push(Group {
                name,
                base,
                balance,
            });
            conditions.extend(balance.additional.keys().map(String::as_str));
        }
        let highest = extreme(&groups, &conditions, true, &mut result.counterexamples)?;
        let lowest = extreme(&groups, &conditions, false, &mut result.counterexamples)?;
        if highest.is_some() || lowest.is_some() {
            result.comparison = Some(Comparison { highest, lowest });
        }
        Ok(result)
    }
}

fn extreme(
    groups: &[Group<'_>],
    conditions: &BTreeSet<&str>,
    highest: bool,
    counterexamples: &mut Vec<Counterexample>,
) -> Result<Option<Vec<String>>, ReadError> {
    let leading = |a: Amount, b: Amount| if highest { a > b } else { a < b };
    let lead = |a: Amount, b: Amount| {
        if highest {
            a.apply(b, true)
        } else {
            b.apply(a, true)
        }
    };
    let Some(pivot) = groups
        .iter()
        .reduce(|a, b| if leading(b.base, a.base) { b } else { a })
    else {
        return Ok(None);
    };
    let before: Vec<_> = groups
        .iter()
        .filter(|g| g.base == pivot.base)
        .map(|g| g.name.to_owned())
        .collect();
    let mut best: Option<Vec<&str>> = None;
    for other in groups {
        let gap = lead(pivot.base, other.base)?;
        let mut gains = Vec::new();
        for &key in conditions {
            // Net the same switch across both groups before ranking it.
            let gain = lead(other.change(key), pivot.change(key))?;
            if gap == Amount::default() && gain != Amount::default() {
                // A single unequal change breaks an existing tie.
                best = Some(vec![key]);
                break;
            }
            if gain > Amount::default() {
                gains.push((gain, key));
            }
        }
        if best.as_ref().is_some_and(|keys| keys.len() == 1) {
            break;
        }
        // The largest k positive gains close at least as much of the gap
        // as any k switches. Equality already changes the full set of ties.
        gains.sort_by_key(|&(value, _)| std::cmp::Reverse(value));
        let mut sum = Amount::default();
        for (i, &(gain, _)) in gains.iter().enumerate() {
            sum = sum.apply(gain, false)?;
            if sum >= gap {
                if best.as_ref().is_none_or(|keys| i + 1 < keys.len()) {
                    best = Some(gains[..=i].iter().map(|&(_, key)| key).collect());
                }
                break;
            }
        }
    }
    let Some(mut keys) = best else {
        return Ok(Some(before));
    };
    keys.sort_unstable();
    // Recompute all groups. A third group may also move or join the tie.
    let mut after = Vec::new();
    let mut value = None;
    for group in groups {
        let amount = group.with(&keys)?;
        if value.is_none_or(|current| leading(amount, current)) {
            value = Some(amount);
            after.clear();
        }
        if value == Some(amount) {
            after.push(group.name.to_owned());
        }
    }
    let change = Change {
        conditions: keys.into_iter().map(str::to_owned).collect(),
        before,
        after,
    };
    counterexamples.push(if highest {
        Counterexample::Highest(change)
    } else {
        Counterexample::Lowest(change)
    });
    Ok(None)
}
