//! Check the reader's claimed event dates against the same civil calendar
//! used by retrieval. Do not infer an event time from when it was reported.

use chrono::{Datelike, Months, NaiveDate};
use serde::Serialize;

use super::super::calendar::{Window, reporting_window};
use super::{ReadError, State};

#[derive(Debug, Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Calendar,
    Rolling,
}

#[derive(Debug, Serialize, Clone, Copy)]
pub struct Period {
    pub kind: Kind,
    pub start: NaiveDate,
    pub end: NaiveDate,
}
impl Period {
    pub(super) fn for_question(question: &str, date: NaiveDate) -> Option<Self> {
        let (kind, start, end) = match reporting_window(question, date)? {
            Window::Calendar(a, b) => (Kind::Calendar, a, b),
            Window::Rolling(a, b) => (Kind::Rolling, a, b),
        };
        Some(Self { kind, start, end })
    }
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Undated,
    Unscoped,
    Within,
    Overlap,
    Outside,
}

fn day(text: &str) -> Option<NaiveDate> {
    let d = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    (d.year() > 0 && text.len() == 10 && d.to_string() == text).then_some(d)
}

/// A year or month remains a range. Using its first day as an event would
/// silently move some ambiguous records outside a rolling window.
fn interval(text: &str) -> Option<(NaiveDate, NaiveDate)> {
    if let Some((a, b)) = text.split_once("..") {
        let (first, last) = (day(a)?, day(b)?);
        return (first <= last).then_some((first, last));
    }
    let (start, months) = match text.len() {
        4 => (day(&format!("{text}-01-01"))?, 12),
        7 => (day(&format!("{text}-01"))?, 1),
        _ => {
            let exact = day(text)?;
            return Some((exact, exact));
        }
    };
    Some((
        start,
        start.checked_add_months(Months::new(months))?.pred_opt()?,
    ))
}

pub(super) fn placement(
    when: &str,
    period: Option<Period>,
    state: State,
) -> Result<Placement, ReadError> {
    if when == "?" {
        return Ok(Placement::Undated);
    }
    let (first, last) = interval(when).ok_or(ReadError::Date)?;
    let Some(window) = period else {
        return Ok(Placement::Unscoped);
    };
    let status = if last < window.start || first > window.end {
        Placement::Outside
    } else if first >= window.start && last <= window.end {
        Placement::Within
    } else {
        Placement::Overlap
    };
    if state.contributes()
        && !matches!(state, State::Maybe | State::MaybeRefund)
        && status != Placement::Within
    {
        return Err(ReadError::Window);
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_leap_days_and_unknown_precision() {
        assert_eq!(interval("2024-02").unwrap().1, day("2024-02-29").unwrap());
        assert_eq!(interval("9999").unwrap().1, day("9999-12-31").unwrap());
        assert_eq!(interval("2024-02-30"), None);
        assert_eq!(interval("2024-01-01..2024-01-01"), interval("2024-01-01"));
        assert_eq!(placement("?", None, State::Add), Ok(Placement::Undated));
        assert_eq!(placement("2025", None, State::Add), Ok(Placement::Unscoped));
    }
}
