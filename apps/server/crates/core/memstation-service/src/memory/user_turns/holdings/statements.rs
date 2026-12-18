//! Inspect only user-authored clauses. All output still comes from the original span.
use super::{Index, extract_query_terms};
use crate::memory::salience::{assertions, mentions_price, states_context};
use regex::Regex;
use std::sync::LazyLock;

// Uncertain counts remain available to the normal ranking. They cannot
// justify displacing other turns, or validating another statement.
pub(super) fn ambiguous(text: &str) -> bool {
    static EXAMPLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bexamples?\b").unwrap());
    EXAMPLE.is_match(text) || qualified_context(text)
}

// An example in an assertion can make its number hypothetical. In a
// request for an explanation, the example is the requested output.
pub(super) fn qualified_context(text: &str) -> bool {
    static UNCERTAIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:if|maybe|perhaps|suppose|hypothetical|not|no|none|never|",
            r"belong(?:s|ed)?|sold|returned|gave away|donated|used to|or so|for sale|on loan|",
            r"for (?:a |my )?friend|someone else|reserv\w*|pending|on (?:order|hold)|order(?:ed)?|",
            r"wish ?list|cart|to (?:buy|order|purchase))\b|n['’]t\b",
            r"|假设|假設|预订|預訂|代管|保管|可能|没有|沒有|并非|不是|不属|不屬|",
            r"送人|卖出|賣出|售出|卖掉|賣掉|购物车|購物車|愿望清单|願望清單",
        ))
        .unwrap()
    });
    UNCERTAIN.is_match(text) || mentions_price(text)
}

pub(super) fn own_statement(clause: &str) -> bool {
    static AUTHOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:(?:i|we)\b|我[们們]?[^的们們])").unwrap());
    AUTHOR.is_match(clause.trim_start())
}

fn counted_subject<'a>(body: &'a str, query: &str) -> Option<&'a str> {
    static HOLDING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:i|we)(?: already| actually| currently| now| still| also| only| just)? ",
            r"(?:have|own|keep|hold|use) (?:a total of |exactly )?",
            r"(?:[1-9][0-9]{0,2}|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve) ",
            r"([a-z]+(?: [a-z]+){0,2}?)(?:$|[.,;!]|\s+(?:in|on|at|by|that|which|above|below|",
            r"from|to|near|with|left|right)\b)",
        ))
        .unwrap()
    });
    static HAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^我[们們]?(?:目前|现在|現在|一共|总共|總共|还|還|也|只)?",
            r"(?:拥有|擁有|持有|有|使用)(?:[1-9][0-9]{0,2}|[一二两兩三四五六七八九十百]{1,5})",
            r"([件个個本张張套把台臺双雙座支份册冊只隻部枚辆輛幅箱瓶盆条條块塊架间間])",
            r"(\p{Han}{2,6}?)(?:[，。！,;；]|放在|摆在|擺在|$)",
        ))
        .unwrap()
    });
    if let Some(c) = HOLDING.captures(body) {
        let item = c.get(1)?.as_str();
        if item.split_whitespace().any(|w| {
            matches!(
                w.to_ascii_lowercase().as_str(),
                "or" | "and" | "for" | "of" | "the"
            )
        }) {
            return None;
        }
        return Some(item);
    }
    let c = HAN.captures(body)?;
    let subject = c.get(2)?;
    let phrase = &body[c.get(1)?.start()..subject.end()];
    query.contains(phrase).then_some(subject.as_str())
}

// Require the possessive or holding verb to refer to the subject here,
// rather than a different topic in the same sentence.
pub(super) fn confirms(clause: &str, index: &Index<'_>, term: usize) -> bool {
    static OWNED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:my|our|have|own|keep|use|hold) ([a-z]+(?: [a-z]+){0,2})\b",
            r"|(?:拥有|擁有|使用|有|在用|收藏)(\p{Han}{2,7})",
        ))
        .unwrap()
    });
    states_context(clause)
        && OWNED.captures_iter(clause).any(|c| {
            let Some(subject) = c.get(1).or_else(|| c.get(2)) else {
                return false;
            };
            let phrase = subject
                .as_str()
                .split_whitespace()
                .take_while(|w| {
                    !matches!(
                        w.to_ascii_lowercase().as_str(),
                        "and" | "or" | "for" | "with" | "to" | "at" | "on" | "in" | "of" | "about"
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            extract_query_terms(&phrase)
                .iter()
                .any(|s| index.terms.get(s) == Some(&term))
        })
}

// A correction can refer back to the counted objects. A different
// transaction in another sentence cannot cancel a possession by itself.
fn revises(text: &str, subject: &str) -> bool {
    static CORRECTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:mistaken|none (?:are|were) mine|not mine|no longer mine)\b",
            r"|不是我的|不属于我|不屬於我|说错了|說錯了",
        ))
        .unwrap()
    });
    static TRANSFER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:sold|returned|gave|donated|discarded|lost|lent|no longer)\b",
            r"|送人|送走|送给|送給|退回|归还|歸還|卖出|賣出|售出|卖掉|賣掉",
        ))
        .unwrap()
    });
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:it|them|these|those|both|all)\b|它们|它們|这些|這些|全部|都").unwrap()
    });
    CORRECTION.is_match(text)
        || TRANSFER.is_match(text)
            && (REFERENCE.is_match(text)
                || text
                    .to_ascii_lowercase()
                    .contains(&subject.to_ascii_lowercase()))
}

pub(super) fn report<'a>(text: &'a str, query: &str) -> Option<&'a str> {
    let mut parts = assertions(text);
    let found = parts
        .by_ref()
        .filter(|part| !ambiguous(part))
        .find_map(|clause| counted_subject(clause.trim(), query))?;
    let head = found.split_whitespace().next_back()?;
    (!parts.any(|rest| revises(rest, head))).then_some(found)
}

pub(super) fn item(subject: &str, index: &Index<'_>) -> Option<usize> {
    let head = subject.split_whitespace().next_back()?;
    extract_query_terms(head)
        .into_iter()
        .filter(|s| s.chars().nth(1).is_some())
        .find_map(|s| index.terms.get(&s).copied())
}
