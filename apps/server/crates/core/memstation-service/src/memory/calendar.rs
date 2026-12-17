//! Calendar matches are soft evidence for excerpt selection. A recording
//! date is not necessarily the date of any event in the message.

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Days, FixedOffset, Months, NaiveDate, Weekday};
use regex::{Captures, Regex};

static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?<iso>[0-9]{4}-[0-9]{2}-[0-9]{2})",
        r"|\b(?<day>today|yesterday|day before yesterday)\b|(?<zh_day>今天|昨天|前天)",
        r"|\blast\s+(?<weekday>monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b",
        r"|上(?:周|週|星期)(?<zh_weekday>[一二三四五六日天])",
        r"|\b(?<amount>[0-9]+|a|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve)\s+",
        r"(?<unit>days?|weeks?)\s+ago\b",
        r"|(?<zh_amount>[0-9]+|[零一二两兩三四五六七八九十百千万萬]+)\s*(?<zh_unit>天|周|週|星期)前",
    ))
    .unwrap()
});

static PERIOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:past|last)\s+(?:(?<amount>[0-9]+|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve)\s+)?",
        r"(?<unit>days?|weeks?|months?|years?)\b",
        r"|(?:过去|過去|最近)(?<zh_amount>[0-9]+|[零一二两兩三四五六七八九十百千万萬]+)(?:个|個)?(?<zh_unit>天|周|週|星期|月|年)",
    ))
    .unwrap()
});

pub(super) fn quantity(amount: &str) -> Option<u32> {
    // Match the entire numeral, so an unsupported quantity never turns
    // into a match on just its last digit.
    if let Some((tens, ones)) = amount.split_once('十') {
        let digit = |s: &str| {
            "一二三四五六七八九"
                .chars()
                .position(|d| s.starts_with(d) && s.len() == d.len_utf8())
                .map(|i| i as u32 + 1)
        };
        let high = if tens.is_empty() { 1 } else { digit(tens)? };
        let low = if ones.is_empty() { 0 } else { digit(ones)? };
        return Some(high * 10 + low);
    }
    Some(match amount.to_ascii_lowercase().as_str() {
        "a" | "one" | "一" => 1,
        "two" | "二" | "两" | "兩" => 2,
        "three" | "三" => 3,
        "four" | "四" => 4,
        "five" | "五" => 5,
        "six" | "六" => 6,
        "seven" | "七" => 7,
        "eight" | "八" => 8,
        "nine" | "九" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        other => other.parse().ok()?,
    })
}

fn period_start(c: Captures<'_>, anchor: NaiveDate) -> Option<NaiveDate> {
    let n = c
        .name("amount")
        .or_else(|| c.name("zh_amount"))
        .map_or(Some(1), |m| quantity(m.as_str()))?;
    let unit = c.name("unit").or_else(|| c.name("zh_unit"))?;
    subtract(anchor, n, unit.as_str())
}

fn subtract(anchor: NaiveDate, n: u32, unit: &str) -> Option<NaiveDate> {
    match unit.to_ascii_lowercase().as_str() {
        "day" | "days" | "天" => anchor.checked_sub_days(Days::new(n.into())),
        "week" | "weeks" | "周" | "週" | "星期" => {
            anchor.checked_sub_days(Days::new(u64::from(n) * 7))
        }
        "month" | "months" | "月" => anchor.checked_sub_months(Months::new(n)),
        "year" | "years" | "年" => anchor.checked_sub_months(Months::new(n.checked_mul(12)?)),
        _ => None,
    }
}

/// A question's window describes what to count. It never dates a source
/// event, nor can the recording time exclude an otherwise relevant source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Window {
    Rolling(NaiveDate, NaiveDate),
    Calendar(NaiveDate, NaiveDate),
}

fn period_boundary(date: NaiveDate, unit: &str) -> Option<NaiveDate> {
    let unit = unit.trim_end_matches('s');
    if unit.ends_with("month") || unit.ends_with('月') {
        date.with_day(1)
    } else if unit.ends_with("year") || unit.ends_with('年') {
        date.with_ordinal(1)
    } else {
        date.checked_sub_days(Days::new(date.weekday().num_days_from_monday().into()))
    }
}

static CALENDAR_PERIOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:this|last|previous)\s+(?:week|month|year)\b",
        r"|本周|本週|本月|今年|本年|上周|上週|上个月|上個月|上月|去年",
    ))
    .unwrap()
});

/// A shared date can help rank a report without identifying its subject.
/// Remove only the recognized spans, so e.g. "days" in "days worked in
/// the past ten days" remains a legitimate unit outside the time window.
pub(super) fn without_date_references(text: &str) -> String {
    let text = REFERENCE.replace_all(text, " ");
    let text = PERIOD.replace_all(&text, " ");
    CALENDAR_PERIOD.replace_all(&text, " ").into_owned()
}

static QUALIFIED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)[0-9]{4}|\b(?:between|since|until|before|after|yesterday|today|tomorrow)\b",
        r"|\bfrom\s+\d+(?:[./:-]\d+)?\s+(?:until|to|through)\b",
        r"|\b(?:jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|jun(?:e)?|jul(?:y)?|",
        r"aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\b",
        r"|\b(?:last|previous)\s+(?:week|month|year)\s+of\b",
        r"|\b(?:next\s+(?:week|month|year)|(?:past|last)\s+(?:days|weeks|months|years))\b",
        r"|\b[0-9]{1,2}/[0-9]{1,2}\b|明年|下个?月|下個月|下周|下週",
        r"|\b(?:mon|tues|wednes|thurs|fri|satur|sun)day\b",
        r"|[0-9一二三四五六七八九十]+月|自从|自從|截至|之前|之后|之後|昨天|今天|[周週][一二三四五六日天末]",
    ))
    .unwrap()
});

pub(super) fn question_window(text: &str, anchor: NaiveDate) -> Option<Window> {
    if !(1..=9999).contains(&anchor.year()) || QUALIFIED.is_match(text) || REFERENCE.is_match(text)
    {
        return None;
    }
    let mut periods = PERIOD.captures_iter(text);
    let rolling = periods.next();
    let mut calendar = CALENDAR_PERIOD.captures_iter(text);
    let fixed = calendar.next();
    if periods.next().is_some() || calendar.next().is_some() {
        return None;
    }
    if let Some(c) = fixed {
        let term = c.get(0)?;
        if let Some(r) = rolling {
            if r.get(0)?.range() != term.range() {
                return None;
            }
            // "Last month" names a calendar month, whereas "in the last
            // month" ordinarily asks about a recent, rolling period.
            if text[..term.start()]
                .split_whitespace()
                .next_back()
                .is_some_and(|s| s.eq_ignore_ascii_case("the"))
            {
                let first = period_start(r, anchor)?;
                return (first.year() > 0).then_some(Window::Rolling(first, anchor));
            }
        }
        let term = term.as_str().to_ascii_lowercase();
        let current = term.starts_with("this") || term.starts_with(['本', '今']);
        let end = if current {
            anchor
        } else {
            period_boundary(anchor, &term)?.pred_opt()?
        };
        let first = period_boundary(end, &term)?;
        return (first.year() > 0).then_some(Window::Calendar(first, end));
    }
    let first = period_start(rolling?, anchor)?;
    (first < anchor && first.year() > 0).then_some(Window::Rolling(first, anchor))
}

// Explicit inclusivity or completed units determine different endpoints.
// Only the reader uses these refinements. A later report can still describe
// an event inside the requested window.
static EXPLICIT_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:last|past|previous)\s+",
        r"(?:(?<n>[0-9]+|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve)\s+)?",
        r"(?:(?:full|complete|calendar)\s+(?<unit>weeks?|months?|years?)\b",
        r"|days?\b\s*,?\s*\(?including\s+today\b\)?)",
        r"|(?:上|过去|過去|最近)(?<count>[0-9]+|[零一二两兩三四五六七八九十百千万萬]+)?[个個]?",
        r"(?:完整|自然)(?<period>周|週|星期|月|年)",
        r"|(?:过去|過去|最近)(?<days>[0-9]+|[零一二两兩三四五六七八九十百千万萬]+)天",
        r"[\s,，(（]*(?:含|包括)今天[)）]?",
        r"|包括今天在[内內]的(?:过去|過去|最近)(?<inclusive>[0-9]+|[零一二两兩三四五六七八九十百千万萬]+)天",
    )).unwrap()
});

pub(super) fn reporting_window(text: &str, anchor: NaiveDate) -> Option<Window> {
    let Some(span) = EXPLICIT_SPAN.captures(text) else {
        return question_window(text, anchor);
    };
    let term = span.get(0)?;
    let rest = &text[term.end()..];
    // Do not pick one side of a comparison, or a period qualified by
    // another date. The matched "including today" is part of this span.
    if !(1..=9999).contains(&anchor.year())
        || (term.as_str().ends_with(['周', '週', '期'])
            && rest.starts_with(['一', '二', '三', '四', '五', '六', '日', '天', '末']))
        || rest
            .split_whitespace()
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("of"))
        || [&text[..term.start()], rest].iter().any(|s| {
            QUALIFIED.is_match(s)
                || REFERENCE.is_match(s)
                || PERIOD.is_match(s)
                || CALENDAR_PERIOD.is_match(s)
                || EXPLICIT_SPAN.is_match(s)
        })
    {
        return None;
    }
    let number = ["n", "count", "days", "inclusive"]
        .into_iter()
        .find_map(|key| span.name(key));
    let unit = span.name("unit").or_else(|| span.name("period"));
    let count = match number {
        Some(m) => quantity(m.as_str())?,
        None if unit.is_some_and(|u| !u.as_str().to_ascii_lowercase().ends_with('s'))
            && (term.as_str().is_ascii() || term.as_str().starts_with('上')) =>
        {
            1
        }
        None => return None,
    };
    if count == 0 {
        return None;
    }
    let (first, end) = if let Some(unit) = unit {
        let unit = unit.as_str().to_ascii_lowercase();
        let boundary = period_boundary(anchor, &unit)?;
        (subtract(boundary, count, &unit)?, boundary.pred_opt()?)
    } else {
        (
            anchor.checked_sub_days(Days::new(u64::from(count - 1)))?,
            anchor,
        )
    };
    (first.year() > 0).then_some(Window::Calendar(first, end))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reference {
    date: NaiveDate,
    // Weeks are often rounded. Do not require the exact weekday in that case.
    rounded: bool,
}

fn resolve(text: &str, c: Captures<'_>, anchor: NaiveDate) -> Option<Reference> {
    let mut rounded = false;
    let days = if let Some(value) = c.name("iso") {
        if text[..value.start()].ends_with(|c: char| c.is_ascii_digit())
            || text[value.end()..].starts_with(|c: char| c.is_ascii_digit())
        {
            return None;
        }
        return Some(Reference {
            date: NaiveDate::parse_from_str(value.as_str(), "%Y-%m-%d").ok()?,
            rounded,
        });
    } else if let Some(value) = c.name("day").or_else(|| c.name("zh_day")) {
        match value.as_str().to_ascii_lowercase().as_str() {
            "today" | "今天" => 0,
            "yesterday" | "昨天" => 1,
            _ => 2,
        }
    } else if let Some(value) = c.name("weekday") {
        let day: Weekday = value.as_str().parse().ok()?;
        let elapsed = anchor.weekday().num_days_from_monday() + 7 - day.num_days_from_monday();
        u64::from((elapsed - 1) % 7 + 1)
    } else if let Some(value) = c.name("zh_weekday") {
        // 上周 refers to the previous calendar week, including its Sunday.
        let day = "一二三四五六日天"
            .chars()
            .position(|d| value.as_str().starts_with(d))?;
        u64::from(anchor.weekday().num_days_from_monday()) + 7 - day.min(6) as u64
    } else {
        let amount = c.name("amount").or_else(|| c.name("zh_amount"))?;
        let n = u64::from(quantity(amount.as_str())?);
        let unit = c.name("unit").or_else(|| c.name("zh_unit"))?;
        rounded = !unit.as_str().starts_with(['d', 'D', '天']);
        if rounded { n * 7 } else { n }
    };
    Some(Reference {
        date: anchor.checked_sub_days(Days::new(days))?,
        rounded,
    })
}

pub(super) struct References {
    points: Vec<Reference>,
    period: Option<std::ops::RangeInclusive<NaiveDate>>,
}

impl References {
    fn points(text: &str, anchor: NaiveDate) -> impl Iterator<Item = Reference> {
        REFERENCE
            .captures_iter(text)
            .take(8)
            .filter_map(move |c| resolve(text, c, anchor))
    }

    pub(super) fn parse(text: &str, anchor: NaiveDate) -> Self {
        Self {
            points: Self::points(text, anchor).collect(),
            period: question_window(text, anchor).map(|window| match window {
                Window::Calendar(start, end) | Window::Rolling(start, end) => start..=end,
            }),
        }
    }

    pub(super) fn in_period(&self, recorded: DateTime<FixedOffset>) -> bool {
        recorded.timestamp() != 0
            && self
                .period
                .as_ref()
                .is_some_and(|range| range.contains(&recorded.date_naive()))
    }

    pub(super) fn support(&self, quote: &str, recorded: DateTime<FixedOffset>) -> f64 {
        if self.points.is_empty() || recorded.timestamp() == 0 {
            return 0.0;
        }
        let day = recorded.date_naive();
        let mentions: Vec<_> = Self::points(quote, day).collect();
        let mut best: f64 = 0.0;
        for q in &self.points {
            let matches = |date: NaiveDate, rounded: bool| {
                q.date == date || ((rounded || q.rounded) && (q.date - date).num_days().abs() <= 3)
            };
            if matches(day, false) {
                best = best.max(0.95);
            }
            if mentions.iter().any(|m| matches(m.date, m.rounded)) {
                return 1.2;
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(iso: &str) -> NaiveDate {
        iso.parse().unwrap()
    }

    #[test]
    fn removing_date_spans_retains_the_requested_unit_and_subject() {
        for (query, expected) in [
            ("days worked in the past ten days", "days worked in the"),
            ("last Friday and yesterday", "and"),
            ("今年上周三参赛", "参赛"),
            ("2026-03-12 之前过去两周的天数", "之前 的天数"),
            ("previous month purchases", "purchases"),
            ("last visit", "last visit"),
        ] {
            let terms = without_date_references(query);
            assert_eq!(
                terms.split_whitespace().collect::<Vec<_>>().join(" "),
                expected
            );
        }
    }

    #[test]
    fn reporting_windows_separate_calendar_and_rolling_boundaries() {
        let day = date("2024-03-31");
        for q in ["last month", "上个月", "上個月", "previous month"] {
            assert_eq!(
                question_window(q, day),
                Some(Window::Calendar(date("2024-02-01"), date("2024-02-29"))),
                "{q}"
            );
        }
        for q in [
            "in the last month",
            "past month",
            "过去一个月",
            "過去一個月",
        ] {
            assert_eq!(
                question_window(q, day),
                Some(Window::Rolling(date("2024-02-29"), day)),
                "{q}"
            );
        }
        assert_eq!(
            question_window("past year", date("2024-02-29")),
            Some(Window::Rolling(date("2023-02-28"), date("2024-02-29")))
        );
        assert_eq!(
            question_window("本周", date("2025-01-01")),
            Some(Window::Calendar(date("2024-12-30"), date("2025-01-01")))
        );
        assert_eq!(
            question_window("last week", date("2025-01-01")),
            Some(Window::Calendar(date("2024-12-23"), date("2024-12-29")))
        );
        assert_eq!(
            question_window("今年", day),
            Some(Window::Calendar(date("2024-01-01"), day))
        );
        assert_eq!(
            question_window("last year", day),
            Some(Window::Calendar(date("2023-01-01"), date("2023-12-31")))
        );
    }

    #[test]
    fn explicit_reporting_spans_are_inclusive_and_leave_candidate_scoring_unchanged() {
        let day = date("2024-03-01");
        for (q, start, end) in [
            ("the previous calendar month", "2024-02-01", "2024-02-29"),
            ("上一个自然月", "2024-02-01", "2024-02-29"),
            ("last 2 complete months", "2024-01-01", "2024-02-29"),
            ("過去兩個完整月", "2024-01-01", "2024-02-29"),
            ("the past two full weeks", "2024-02-12", "2024-02-25"),
            ("过去两个完整周", "2024-02-12", "2024-02-25"),
            ("previous calendar year", "2023-01-01", "2023-12-31"),
            ("上个自然年", "2023-01-01", "2023-12-31"),
            ("past 3 days, including today", "2024-02-28", "2024-03-01"),
            ("last one day including today", "2024-03-01", "2024-03-01"),
            ("包括今天在内的过去7天", "2024-02-24", "2024-03-01"),
            ("過去七天（含今天）", "2024-02-24", "2024-03-01"),
        ] {
            assert_eq!(
                reporting_window(q, day),
                Some(Window::Calendar(date(start), date(end))),
                "{q}"
            );
            assert!(References::parse(q, day).period.is_none(), "{q}");
        }
        for q in [
            "last 0 days including today",
            "last 4294967295 days including today",
            "last 0 full weeks",
            "last 4294967295 complete years",
            "last complete months",
            "past 3 calendar months and last week",
            "last full week and previous calendar month",
            "上个自然月和今年",
            "last full week of June",
            "last full week of school",
            "past 7 days including today vs the past 7 days including today",
            "上一個完整週三",
            "过去两周三天含今天",
            "past 4 days including today and yesterday",
            "previous calendar year through 2023-06-30",
            "past 4 days excluding today",
            "过去十天含今天和上个月",
            "过去一百个完整月",
        ] {
            assert_eq!(reporting_window(q, day), None, "{q}");
        }
        for date in [NaiveDate::MIN, date("0001-01-01"), NaiveDate::MAX] {
            assert!(reporting_window("last complete year", date).is_none());
        }
    }

    #[test]
    fn ambiguous_partial_or_invalid_periods_do_not_set_a_computed_limit() {
        for q in [
            "this month vs last month",
            "past three weeks and this year",
            "last month from 5/4 to 5/8",
            "this year through June",
            "past week ending yesterday",
            "since the last week of school",
            "last week on Wednesday",
            "last month or next week",
            "over the past months",
            "past week ending 7/31",
            "last year ending 2017-01-01",
            "past 0 days",
            "past 4294967295 years",
            "past 4294967295 weeks",
            "上周一到本周五",
            "上周四",
            "今年三月",
            "去年和今年",
            "上个月和下个月",
            "上週或下週",
        ] {
            assert_eq!(question_window(q, date("2024-05-01")), None, "{q}");
        }
        assert!(question_window("last year", date("0001-01-01")).is_none());
        assert!(question_window("over the last month", date("0001-01-31")).is_none());
        assert!(question_window("past month", NaiveDate::MIN).is_none());
    }

    #[test]
    fn calendar_boundaries_hold_over_a_gregorian_cycle() {
        for year in 2000..2400 {
            for month in 1..=12 {
                let start = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
                let end = start.pred_opt().unwrap();
                let first = end.with_day(1).unwrap();
                assert_eq!(
                    question_window("last month", start),
                    Some(Window::Calendar(first, end))
                );
                assert_eq!(
                    reporting_window("previous calendar month", start),
                    Some(Window::Calendar(first, end))
                );
                let anchor = first
                    .checked_add_months(Months::new(2))
                    .unwrap()
                    .pred_opt()
                    .unwrap();
                let clipped = first.with_day(anchor.day().min(end.day())).unwrap();
                assert_eq!(
                    question_window("过去一个月", anchor),
                    Some(Window::Rolling(clipped, anchor))
                );
                let Some(Window::Calendar(mon, sun)) = question_window("上周", start) else {
                    panic!("no previous week for {start}");
                };
                assert_eq!(mon.weekday(), Weekday::Mon);
                assert_eq!(sun.weekday(), Weekday::Sun);
                assert_eq!((sun - mon).num_days(), 6);
                assert!((1..=7).contains(&(start - sun).num_days()));
            }
        }
    }

    #[test]
    fn local_weekdays_differ_from_previous_calendar_week() {
        let anchor = date("2024-03-01"); // Friday
        for (text, expected) in [
            ("last Friday", "2024-02-23"),
            ("LAST THURSDAY", "2024-02-29"),
            ("上週四", "2024-02-22"),
            ("上星期天", "2024-02-25"),
            ("the day before yesterday", "2024-02-28"),
            ("two weeks ago", "2024-02-16"),
            ("前天", "2024-02-28"),
            ("十二天前", "2024-02-18"),
            ("二十一天前", "2024-02-09"),
            ("两星期前", "2024-02-16"),
        ] {
            let r = References::parse(text, anchor);
            assert_eq!(r.points.len(), 1, "{text}");
            assert_eq!(r.points[0].date, date(expected), "{text}");
        }
    }

    #[test]
    fn rolling_months_clip_to_leap_day_and_multiple_windows_do_not_filter() {
        let today = date("2024-03-31");
        for text in ["past month", "last one month", "过去一个月"] {
            let q = References::parse(text, today);
            assert_eq!(q.period, Some(date("2024-02-29")..=today), "{text}");
            assert!(q.in_period("2024-02-29T00:01:00+11:00".parse().unwrap()));
            assert!(!q.in_period("2024-02-28T23:59:00-05:00".parse().unwrap()));
            assert!(!q.in_period("2024-04-01T00:00:00+12:00".parse().unwrap()));
        }
        assert!(
            References::parse("past week vs last month", today)
                .period
                .is_none()
        );
        // A source or comparison introduced by "from" is not a date.
        for q in [
            "revenue from shipments in the past month",
            "last month from high to low",
        ] {
            assert!(References::parse(q, today).period.is_some());
        }
    }

    #[test]
    fn invalid_days_empty_timestamps_and_unbounded_counts_do_not_add_support() {
        let anchor = date("2026-04-09");
        for bad in [
            "2026-02-29",
            "12345-05-10",
            "2026-05-071",
            "三百零一天前",
            "4294967295 weeks ago",
            "past 4294967295 years",
            "past 4294967295 months",
        ] {
            let r = References::parse(bad, anchor);
            assert!(r.points.is_empty() && r.period.is_none(), "{bad}");
        }
        let q = References::parse("yesterday", anchor);
        assert_eq!(
            q.support("2026-04-08", DateTime::UNIX_EPOCH.fixed_offset()),
            0.0
        );
        assert!(
            References::parse("yesterday", NaiveDate::MIN)
                .points
                .is_empty()
        );
        assert_eq!(
            References::parse(&"yesterday ".repeat(1000), anchor)
                .points
                .len(),
            8
        );
    }
}
