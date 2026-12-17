//! Measurement cues only affect the order of original statements. Never
//! convert a quantity, infer its owner or treat a bare number as a measure.

use std::sync::LazyLock;

use regex::Regex;

pub(super) struct Dimension {
    request: Regex,
    quantity: Regex,
}

impl Dimension {
    fn new(name: &str, units: &str) -> Self {
        Self {
            request: Regex::new(&format!(r"(?i)(?:{name}|(?:^|[^a-z])(?:{units}))")).unwrap(),
            quantity: Regex::new(&format!(r"(?i)\d\s*[-–]?\s*(?:{units})")).unwrap(),
        }
    }

    pub fn requested(query: &str) -> Option<&'static Self> {
        static DIMENSIONS: LazyLock<[Dimension; 5]> = LazyLock::new(|| {
            [
                Dimension::new(
                    r"\b(?:weight|mass)\b|重量|总重|總重",
                    r"(?:(?:kilo|milli)?grams?|kg|mg|pounds?|lbs?|ounces?|oz)\b|公斤|千克|毫克|盎司|英磅",
                ),
                Dimension::new(
                    r"\b(?:distance|length|mileage)\b|距离|距離|长度|長度|里程",
                    r"(?:(?:kilo|centi|milli)?met(?:er|re)s?|km|cm|mm|miles?|yards?|feet|ft|inches)\b|公里|千米|英里|英尺|厘米|毫米",
                ),
                Dimension::new(
                    r"\b(?:volume|capacity)\b|容量|体积|體積",
                    r"(?:(?:milli)?lit(?:er|re)s?|ml|gallons?)\b|毫升|公升|加仑|加侖",
                ),
                Dimension::new(
                    r"\bduration\b|时长|時長",
                    r"(?:hours?|hrs?|minutes?|mins?|seconds?|secs?)\b|小时|小時|分钟|分鐘|秒钟|秒鐘",
                ),
                // Years alone often describe elapsed time or experience.
                // Require an explicit age marker on the measurement.
                Dimension::new(
                    r"\b(?:age|ages|how old|years? (?:older|younger))\b|年龄|年齡|[几幾]岁|[几幾]歲",
                    r"years?[-\s]+(?:old|older|younger)\b|[岁歲]",
                ),
            ]
        });
        let mut matches = DIMENSIONS.iter().filter(|d| d.request.is_match(query));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    pub fn contains_quantity(&self, text: &str) -> bool {
        self.quantity.is_match(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_a_quantity_of_the_requested_dimension() {
        for (query, yes, no) in [
            ("total weight", "3.4 lbs", "4 books"),
            ("total miles", "3.6km", "5 kg"),
            ("多少毫升", "2公升", "7小时"),
            ("total hours", "23 minutes", "time 4"),
            (
                "How old was I?",
                "I was 21 years old.",
                "I joined 21 years ago.",
            ),
            (
                "How many years younger am I?",
                "A 28-year-old member",
                "member 28",
            ),
            ("搬家那年我几岁？", "我当时19岁。", "2019年"),
            ("我們的年齡差多少？", "我今年42歲。", "我工作了42年。"),
        ] {
            let unit = Dimension::requested(query).unwrap();
            assert!(unit.contains_quantity(yes));
            assert!(!unit.contains_quantity(no));
        }
        assert!(Dimension::requested("compare weight and volume").is_none());
        assert!(Dimension::requested("How old was I after cycling 30 miles?").is_none());
        assert!(Dimension::requested("How many years did I work there?").is_none());
        assert!(Dimension::requested("how many programs").is_none());
    }
}
