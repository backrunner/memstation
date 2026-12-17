//! Non-negative operands and exact signed subtotals. Unit selection and the
//! meaning of a number are reader decisions. Only explicit ratios execute.

use std::{fmt, sync::LazyLock};

use regex::Regex;

use super::ReadError;

const SCALE: i128 = 1_000_000;

#[derive(PartialEq, Eq)]
enum Dimension {
    Time,
    Length,
    Mass,
    Volume,
}

fn factor(unit: &str) -> Result<(Dimension, i128), ReadError> {
    use Dimension::*;
    match unit {
        "ms" => Ok((Time, 1)),
        "s" => Ok((Time, 1000)),
        "min" => Ok((Time, 60_000)),
        "h" => Ok((Time, 3_600_000)),
        "mm" => Ok((Length, 1)),
        "cm" => Ok((Length, 10)),
        "m" => Ok((Length, 1_000)),
        "km" => Ok((Length, 1_000_000)),
        "mg" => Ok((Mass, 1)),
        "g" => Ok((Mass, 1_000)),
        "kg" => Ok((Mass, 1_000_000)),
        "mL" => Ok((Volume, 1)),
        "L" => Ok((Volume, 1_000)),
        _ => Err(ReadError::Unit),
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Amount(i128);

/// Both token grammars join runs directly or through a single separator
/// (comma, dot or hyphen). Two adjacent characters on each side are enough
/// to detect a split token without scanning the context for each operand.
fn quoted_tokens<'a>(
    pattern: &'static Regex,
    context: &'a str,
    start: usize,
    end: usize,
) -> impl Iterator<Item = &'a str> {
    let left = context[..start]
        .char_indices()
        .rev()
        .nth(1)
        .map_or(0, |(i, _)| i);
    let right = context[end..]
        .char_indices()
        .nth(2)
        .map_or(context.len(), |(i, _)| end + i);
    pattern
        .find_iter(&context[left..right])
        .filter(move |m| left + m.start() >= start && left + m.end() <= end)
        .map(|m| m.as_str())
}

impl Amount {
    pub const ONE: Self = Self(SCALE);

    pub fn parse(raw: &str) -> Result<Self, ReadError> {
        let (whole, fraction) = match raw.split_once('.') {
            Some((_, "")) => return Err(ReadError::Quantity),
            Some(parts) => parts,
            None => (raw, ""),
        };
        if whole.is_empty()
            || whole.len() > 18
            || fraction.len() > 6
            || (whole.starts_with('0') && whole.len() > 1)
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(ReadError::Quantity);
        }
        // At most 24 digits, well inside the signed i128 range.
        let fixed = format!("{whole}{fraction:0<6}");
        fixed.parse().map(Self).map_err(|_| ReadError::Quantity)
    }

    pub fn integer(self) -> bool {
        self.0 % SCALE == 0
    }

    pub fn convert(self, from: &str, to: &str) -> Result<Self, ReadError> {
        let (source, n) = factor(from)?;
        let (target, d) = factor(to)?;
        if source != target || from == to {
            return Err(ReadError::Unit);
        }
        let numerator = self.0.checked_mul(n).ok_or(ReadError::Quantity)?;
        if numerator % d != 0 {
            return Err(ReadError::Unit);
        }
        Ok(Self(numerator / d))
    }

    /// Record that an explicitly selected quantity also occurs as a whole
    /// number word. This flag says nothing about its role in the sentence.
    pub fn word_in(self, context: &str, start: usize, end: usize) -> bool {
        static WORD: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)[a-z]+(?:-[a-z]+)*|[零一二两兩三四五六七八九十百千万萬]+").unwrap()
        });
        quoted_tokens(&WORD, context, start, end).any(|token| {
            !token.eq_ignore_ascii_case("a")
                && super::super::calendar::quantity(token)
                    .is_some_and(|n| i128::from(n) * SCALE == self.0)
        })
    }

    pub fn apply(self, other: Self, subtract: bool) -> Result<Self, ReadError> {
        let value = if subtract {
            self.0.checked_sub(other.0)
        } else {
            self.0.checked_add(other.0)
        };
        value.map(Self).ok_or(ReadError::Quantity)
    }

    /// Check the original boundaries. A reader can quote only part of a price.
    /// This is an audit flag and cannot establish the speaker or unit.
    pub fn literal_in(self, context: &str, start: usize, end: usize) -> bool {
        static NUMBER: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"[0-9]+(?:[.,][0-9]+)*").unwrap());
        quoted_tokens(&NUMBER, context, start, end).any(|value| {
            if !value.contains(',') {
                return Self::parse(value) == Ok(self);
            }
            let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
            let mut parts = whole.split(',');
            if parts.next().is_none_or(|p| p.len() > 3)
                || parts.any(|p| p.len() != 3)
                || fraction.contains(',')
            {
                return false;
            }
            Self::parse(&value.replace(',', "")) == Ok(self)
        })
    }
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0.unsigned_abs();
        let scale = SCALE as u128;
        if self.0 < 0 {
            f.write_str("-")?;
        }
        write!(f, "{}", n / scale)?;
        if !n.is_multiple_of(scale) {
            let fraction = format!("{:06}", n % scale);
            write!(f, ".{}", fraction.trim_end_matches('0'))?;
        }
        Ok(())
    }
}
