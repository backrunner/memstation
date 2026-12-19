//! Prefer statements with concrete information over questions that only
//! repeat the topic. These cues affect ordering, never factual attribution.

use std::sync::LazyLock;

use regex::Regex;

static REPORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:i|we)(?:['’]ve| have)?(?: (?:just|also|even|already|actually|recently|still|previously|once|finally|first|last|never)){0,3} ",
        r"(?:[a-z]{3,}ed|used|had|got|did|bought|sent|sold|went|took|saw|made|gave|spent|found|met|won|ran|read|set|came|lost|left|remember)\b",
        r"|我(?:们|們)?(?:之前|曾|刚|剛|已经|已經|最近|去年|上周|昨天|上次)|我[^。？\n]{1,12}[了过過]",
    ))
    .unwrap()
});

static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""[^"\n]{3,96}"|“[^”\n]{2,96}”|《[^》\n]{2,96}》|「[^」\n]{2,96}」"#).unwrap()
});

/// A quoted name can link an earlier and a later statement, without
/// assuming the two speakers, situations, or events are identical.
pub(super) fn quoted_names(quote: &str) -> impl Iterator<Item = &str> {
    QUOTED.find_iter(quote).take(8).map(|m| m.as_str())
}

static DETAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)[0-9]|\b(?:ago|today|yesterday|recently|just|previous|last|first|since|before|during|after)\b",
        r"|昨天|今天|上周|上週|个月|個月|刚刚|剛剛|之前|最近|首次",
    ))
    .unwrap()
});

static RECENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:just|today|yesterday|recently)\b|刚|剛|今天|昨天|最近").unwrap()
});

/// Remove request wording before looking for a shared subject.
pub(super) fn advice_subject(query: &str) -> Option<String> {
    static ADVICE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:recommend|suggest|advice|recommendations?|suggestions?|tips|ideas|suit me|help me (?:choose|pick|decide))\b",
            r"|推荐|推薦|建议|建議|适合我|適合我|帮我选|幫我選",
        ))
        .unwrap()
    });
    static HISTORY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:did|gave|previous|previously|earlier|last time|used to|remind me|remember)\b",
            r"|上次|之前|当时|當時|曾经|曾經|记得|記得|过的|過的",
        ))
        .unwrap()
    });
    if !ADVICE.is_match(query) || HISTORY.is_match(query) {
        return None;
    }
    Some(ADVICE.replace_all(query, " ").into_owned())
}

static CONDITIONAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:if|suppose|imagine|pretend|hypothetically)\b|如果|假如|假设|假設")
        .unwrap()
});

fn clauses(text: &str) -> impl Iterator<Item = &str> {
    text.split(". ")
        .flat_map(|part| part.split_inclusive(['!', '?', '。', '！', '？', '\n']))
}

fn unquoted_clauses(text: &str) -> impl Iterator<Item = &str> {
    // A follow-up question does not invalidate a separate statement. Keep
    // quotes conservative because they can span more than one sentence.
    static QUOTED_SPEECH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s:])'(?:i|we)\b").unwrap());
    let quoted = text.contains(['"', '“', '”', '「', '」', '‘']) || QUOTED_SPEECH.is_match(text);
    clauses(text).filter(move |s| !quoted && !CONDITIONAL.is_match(s))
}

pub(super) fn assertions(text: &str) -> impl Iterator<Item = &str> {
    unquoted_clauses(text).filter(|s| !s.ends_with(['?', '？']))
}

// Reuse the same count and item boundaries when deciding what to protect.
// A reference number on its own does not describe a collection.
const COUNTED_EN: &str = concat!(
    r"(?:[1-9][0-9]{0,2}|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve) ",
    r"([a-z]+(?: [a-z]+)?)\b",
);
const COUNTED_ZH: &str = concat!(
    r"(?:[1-9][0-9]{0,2}|[一二两兩三四五六七八九十百]{1,5})",
    r"[件个個本张張套把台臺双雙支份册冊只隻部枚辆輛幅箱瓶](\p{Han}{2,4})",
);

// Only a possessive phrase can supply the subject of an inventory.
pub(super) fn possessive_items(text: &str) -> impl Iterator<Item = &str> {
    static ITEMS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"(?i)\b(?:my|our) {COUNTED_EN}|我[们們]?的{COUNTED_ZH}"
        ))
        .unwrap()
    });
    unquoted_clauses(text)
        .flat_map(|s| ITEMS.captures_iter(s))
        .filter_map(|parts| parts.get(1).or_else(|| parts.get(2)).map(|m| m.as_str()))
}

// An embedded clause can be worth keeping even though the whole sentence
// is a question. Never count it as evidence for a different message.
pub(super) fn personal_request(text: &str) -> bool {
    static EMBEDDED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"(?i){PERSONAL}")).unwrap());
    REPORT.is_match(text)
        || states_context(text.trim_end_matches(['?', '？']))
        || EMBEDDED.is_match(text)
}

/// For an inventory, protect counted items even in ordinary requests.
pub(super) fn simple_request(text: &str) -> bool {
    static COUNTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"(?i)\b{COUNTED_EN}|{COUNTED_ZH}")).unwrap());
    help_request(text) && !COUNTED.is_match(text)
}

/// A requested quantity alone cannot establish when an event took place.
/// A calendar reference or a personal account still protects the original.
pub(super) fn can_yield_to_dated_report(text: &str) -> bool {
    help_request(text) && possessive_items(text).next().is_none()
}

fn help_request(text: &str) -> bool {
    static REQUEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)^(?:(?:can|could|would) you (?:please )?help\b|(?:请|請|能否|能不能|能)[帮幫])"#,
            r#"[^".!?。？！“”「」\n]+[?？]$"#,
        ))
        .unwrap()
    });
    let text = text.strip_prefix("user: ").unwrap_or(text).trim();
    REQUEST.is_match(text)
        && !mentions_price(text)
        && !personal_request(text)
        && !super::calendar::has_time_reference(text)
}

/// A first-person activity statement can be useful even without a date.
/// The caller still has to establish topical or independent source support.
pub(super) fn activity_statements(text: &str) -> impl Iterator<Item = &str> {
    static NEGATIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:never|not|no)\b|n['’]t\b|没有|沒有|没去|沒去|未曾|从未|從未|并未|並未",
        )
        .unwrap()
    });
    assertions(text).filter(|s| REPORT.is_match(s) && !NEGATIVE.is_match(s))
}

/// An opening can introduce a possession or situation in present tense.
/// The signal applies only to intact user statements, never assistant prose.
pub(super) fn states_context(text: &str) -> bool {
    static STATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:i|we)\s+(?:(?:currently|still|already)\s+)?(?:have|own|use|keep|live|work|collect)\b",
            r"|\b(?:i|we)['’]ve (?:been|got)\b",
            r"|\b(?:i(?:['’]m| am)|we(?:['’]re| are)) [\p{L}]+ing\b[^.?!\n]{1,60}\b(?:my|our)\b",
            r"|\b(?:my|our)\s+(?:[\p{L}'-]+\s+){1,5}(?:is|are|was|were|has|have)\b",
            r"|我[们們]?(?:目前|现在|現在|还|還|一直)?(?:有|拥有|擁有|使用|在用|住在|养了|養了|收藏)",
        )).unwrap()
    });
    assertions(text).any(|s| STATE.is_match(s))
}

/// A numeric unit can link a paraphrase even when the document never
/// contains the word for the dimension. Otherwise require topical support.
pub(super) fn reports_event(
    text: &str,
    related: bool,
    dimension: Option<&super::measurements::Dimension>,
) -> bool {
    // Serial numbers, by themselves, do not describe dated events. A
    // statement of quantity may instead use number words with no digits.
    static OCCASION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:ago|today|yesterday|recently|just|last|since|during|after)\b",
            r"|\b\d{4}[-/]\d{1,2}[-/]\d{1,2}\b|昨天|今天|上周|上週|个月|個月|刚刚|剛剛|之前|最近",
        ))
        .unwrap()
    });
    static QUANTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:i|we)(?: already| actually| now| currently)? ",
            r"(?:have|own|hold|keep|had|got|bought|made|used|received|ordered) ",
            r"(?:(?:a total of|about|around|exactly|at least) )?",
            r"(?:\d|(?:zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|a dozen|",
            r"twenty|forty|fourteen|(?:thir|fif|six|seven|eigh|nine)(?:teen|ty))\b)",
            r"|我[们們]?(?:已经|已經|一共|总共|總共)?(?:有|买了|買了|收到|持有|用了)[零一二两兩三四五六七八九十百千\d]",
        )).unwrap()
    });
    assertions(text).any(|s| match dimension {
        Some(d) => d.contains_quantity(s) && (related || REPORT.is_match(s)),
        None => related && (QUANTITY.is_match(s) || (REPORT.is_match(s) && OCCASION.is_match(s))),
    })
}

fn prices() -> &'static Regex {
    static PRICE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)(?:[$€£¥￥₹]|\b(?:usd|eur|gbp|cny|jpy|rmb|cad|aud|sgd))\s*\d",
            r"|\d\s*(?:dollars?\b|euros?\b|cents?\b|yuan\b|(?:usd|eur|gbp|cny|jpy|rmb|cad|aud|sgd)\b",
            r"|(?:人民幣|人民币|美|欧|歐|港|日|新|澳|加)?元|英镑|英鎊|块钱|塊錢)",
            r"|\b(?:for free|free of charge|at no (?:cost|charge)|no (?:fee|charge)|",
            r"(?:was|were) (?:entirely |completely |a )?free)\b",
            r"|免费|免費|免收|不收费|不收費",
        ))
        .unwrap()
    });
    &PRICE
}

pub(super) fn mentions_price(text: &str) -> bool {
    prices().is_match(text)
}

pub(super) fn multiple_prices(text: &str) -> bool {
    prices().find_iter(text).nth(1).is_some()
}

/// Match a stated amount or waiver, without interpreting the amount,
/// currency, payer or direction of payment. Dates and invoice numbers
/// alone are insufficient. Leave quotes and proposals to ordinary ranking.
pub(super) fn states_price(text: &str) -> bool {
    static PAYMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:i|we)(?:['’]ve| have)?(?: just| also| already| recently)? ",
            r"(?:paid|sold|was charged|were charged|was refunded|were refunded)\b",
            r"|我(?:们|們)?[^。？\n]{0,14}(?:付的|支付|付款|免收|免费|免費)",
        ))
        .unwrap()
    });
    assertions(text).any(|s| mentions_price(s) && (REPORT.is_match(s) || PAYMENT.is_match(s)))
}

const PERSONAL: &str = concat!(
    r"(?:",
    r"\bi (?:really |usually |always |generally |personally |tend to )?",
    r"(?:prefer|enjoy|like|love|dislike|avoid|hate|cannot eat|can['’]t eat|don['’]t like)\b",
    r"|\bi(?:['’]m| am) (?:allergic to|sensitive to|intolerant of)\b",
    r"|\bmy (?:favou?rite|budget|limit|preference)\b",
    r"|我(?:平时|平時|一般|通常|一直|比较|比較|很|特别|特別|最|更|不|尽量|盡量){0,3}",
    r"(?:喜欢|喜歡|偏好|讨厌|討厭|爱吃|愛吃|不吃|不能吃|避开|避開|避免|对.{1,12}过敏|對.{1,12}過敏|的预算|的預算))",
);

/// A cue to retain the original statement, never an inferred profile value.
/// Require an assertion in the speaker's own words. Quoted speech, questions
/// and conditional examples should not compete for this position.
pub(super) fn states_constraint(text: &str) -> bool {
    static AT_START: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"(?i)(?:^|[,，])\s*{PERSONAL}")).unwrap());
    !text.contains(['"', '“', '”', '「', '」', '‘'])
        && text
            .split_inclusive(['.', '!', '?', '。', '！', '？', '\n'])
            .any(|s| !s.ends_with(['?', '？']) && AT_START.is_match(s) && !CONDITIONAL.is_match(s))
}

/// A repeated choice can be useful evidence for a recommendation. Never
/// turn a hypothetical, quoted preference or casual mention into a profile.
pub(super) fn states_choice(text: &str) -> bool {
    static HABIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)(?:^|[,，])\s*(?:",
            r"i (?:always|usually|typically|often|regularly|generally|consistently) ",
            r"(?:choose|pick|use|buy|wear|order|select|go for)\b",
            r"|i(?: have|['’]ve) been (?:using|choosing|buying|wearing|ordering)\b)",
            r"|我(?:平时|平時|一般|通常|一直|总是|總是|每次|经常|經常|向来|向來)",
            r"(?:会|會|都|喜欢|喜歡){0,2}(?:选|選|使用|用|买|買|穿|订|訂)"
        ))
        .unwrap()
    });
    static ADDITION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)(?:^|[,，])\s*(?:i also (?:prefer|enjoy|like|love|dislike|avoid|hate)\b",
            r"|我也(?:平时|平時|一般|通常|一直|比较|比較|很|特别|特別|最|更|不|尽量|盡量){0,3}",
            r"(?:喜欢|喜歡|偏好|讨厌|討厭|爱吃|愛吃|不吃|不能吃|避开|避開|避免))"
        ))
        .unwrap()
    });
    assertions(text)
        .any(|part| states_constraint(part) || ADDITION.is_match(part) || HABIT.is_match(part))
}

/// Language cues are stable across allocations. The first visible position
/// and the frequency of the matching terms can change with the available space.
pub(super) enum Report {
    Absent,
    Plain,
    Detailed { period: Option<(usize, bool)> },
}

impl Report {
    pub fn parse(quote: &str, in_period: bool) -> Self {
        if !REPORT.is_match(quote) {
            return Self::Absent;
        }
        // "I wondered if..." is an indirect question, not a proposal.
        // A quoted title elsewhere must not hide an independent report.
        let text = quote.strip_prefix("user: ").unwrap_or(quote).trim();
        if CONDITIONAL.find(text).is_some_and(|m| {
            let prefix = text[..m.start()].trim();
            prefix.is_empty() || prefix.eq_ignore_ascii_case("what")
        }) && !clauses(text).any(|s| !CONDITIONAL.is_match(s) && REPORT.is_match(s))
        {
            return Self::Absent;
        }
        if !DETAIL.is_match(quote) {
            return Self::Plain;
        }
        let period = in_period.then(|| {
            let values = quote
                .split(|ch: char| !ch.is_ascii_digit())
                .filter(|part| !part.is_empty())
                .take(3)
                .count();
            (values, RECENT.is_match(quote))
        });
        Self::Detailed { period }
    }

    pub fn weight(&self, earliest: bool, overlap: f64) -> f64 {
        if matches!(self, Self::Absent) {
            return 0.0;
        }
        let affinity = overlap / (overlap + 3.0);
        let mut weight = 0.35 + 0.65 * affinity;
        if let Self::Detailed { period } = self {
            weight += if earliest { 0.65 } else { 0.35 };
            if let Some((values, recent)) = *period {
                weight += 0.6 + 0.25 * values as f64;
                if recent {
                    weight += 0.5;
                }
            }
        }
        weight
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_details_prevent_a_request_from_giving_up_its_slot() {
        for text in [
            "Can you help me move 14 cartons?",
            "Could you help with eleven crates?",
            "Can you help me label the photos from last Friday?",
            "Can you help organize the spare cables I own?",
            "Could you help me find a dish I can eat since I am allergic to nuts?",
            "Can you help me label the pages I never used?",
            "请帮我整理上周的收据好吗？",
            "能不能幫我整理12張照片？",
            "请帮我找一下我在用的工具好吗？",
        ] {
            assert!(!simple_request(text), "{text}");
        }
    }

    #[test]
    fn only_a_single_simple_request_can_yield_its_inventory_slot() {
        for (msg, expected) in [
            ("Can you help me order my stamps by color?", true),
            ("Can you help me arrange the folders in drawer 12?", true),
            ("Can you help me arrange 12 folders?", false),
            ("Could you help me store eleven albums?", false),
            ("能帮忙整理第3页？", true),
            ("能帮忙整理3张照片？", false),
            ("请帮忙把文件分类好吗？", true),
            ("能不能幫忙整理書架？", true),
            (
                "I have a collection of stamps. Can you help me sort it?",
                false,
            ),
            ("Could you help me? I own an old car.", false),
            ("Could you help me sort my five books?", false),
            ("Can you help me store a $45 set?", false),
            ("Can you help me choose? Did I pay for one?", false),
            ("请帮我整理我的五本相册？", false),
        ] {
            assert_eq!(simple_request(msg), expected, "{msg}");
        }
    }

    #[test]
    fn a_number_next_to_a_possessive_is_only_a_subject_hint() {
        for (text, item) in [
            ("Could we sort our 24 wooden toys?", Some("wooden toys")),
            ("Where should I keep my three maps?", Some("maps")),
            ("这是我的六本相册。", Some("相册")),
            ("請幫忙整理我的15張照片。", Some("照片")),
            ("How can I back up my 2019 files?", None),
            ("Could I finish my 12-hour shift?", None),
            ("Imagine my three maps in frames.", None),
            ("She asked, “Could you sort my three maps?”", None),
        ] {
            assert_eq!(possessive_items(text).next(), item, "{text}");
        }
    }

    #[test]
    fn an_explicit_age_does_not_promote_a_proposal_or_quotation() {
        let unit = super::super::measurements::Dimension::requested("How old was I?");
        assert!(unit.is_some());
        for (text, promote) in [
            ("At 42 years old I started a new job.", true),
            ("As a 28-year-old volunteer, I am on the committee.", true),
            ("A friend said, “I am 28 years old.”", false),
            ("Suppose I were 28 years old.", false),
            ("I joined 28 years ago.", false),
            ("我刚入职的时候已经26岁了。", true),
            ("如果我今年26岁呢？", false),
        ] {
            assert_eq!(reports_event(text, true, unit), promote, "{text}");
        }
    }

    #[test]
    fn prices_need_evidence_beyond_a_date_or_reference_number() {
        for s in [
            "I paid €31.95 at checkout.",
            "I paid 31.95 dollars.",
            "We received a refund of 15 dollars.",
            "I got the service at no charge.",
            "I was charged USD 8.",
            "If it rains, will the venue close? I paid $38 for entry.",
            "I paid $8 for materials. What if the meeting is cancelled?",
            "我花了40元。",
            "我买的票免收手续费。",
        ] {
            assert!(states_price(s), "{s}");
        }
        for s in [
            "I received invoice 183 on March 4.",
            "I spent 90 minutes at the station.",
            "If I paid $25, there would be a discount.",
            "If the store offered a discount, we paid $25.",
            "He said, “I paid $300.”",
            "They said 'I paid $300.'",
            "I checked the itinerary. She paid $15.",
            "I paid $200?",
            "Can I get a $5 ticket? I checked the calendar.",
            "我刚收到了5号的票据。",
            "假如我花了90元呢？",
        ] {
            assert!(!states_price(s), "{s}");
        }
    }

    #[test]
    fn advice_and_first_person_constraints_are_distinct_from_recall_or_examples() {
        for q in ["Can you suggest a route?", "哪条路线适合我？"] {
            assert!(advice_subject(q).is_some());
        }
        for q in ["What did you recommend?", "你上次提的建议是什么？"] {
            assert!(advice_subject(q).is_none());
        }
        for text in [
            "I prefer slower journeys. Can you help?",
            "On the road, I usually avoid tolls.",
            "I'm allergic to peanuts.",
            "I don’t like summer travel.",
            "我比较喜欢坐火车。",
            "中午吃饭，我对花生过敏。",
        ] {
            assert!(states_constraint(text), "{text}");
        }
        for text in [
            "Do I like long journeys?",
            "Suppose I prefer walking.",
            "My colleague said, “I prefer coffee.”",
            "If we have time, I prefer to walk.",
            "你觉得我喜欢跑步吗？",
            "她说我喜欢爬山。",
            "如果有空，我喜欢自己做饭。",
        ] {
            assert!(!states_constraint(text), "{text}");
        }
    }

    #[test]
    fn a_request_alone_does_not_get_a_past_report_bonus() {
        for text in [
            "I need a plan today",
            "I was wondering about my plans",
            "We will start next week",
            "Suppose I had 4 spare boxes.",
            "If I had 4 spare boxes, could I fit them all?",
            "如果我买了5件外套，能放下吗？",
        ] {
            assert_eq!(Report::parse(text, true).weight(true, 3.0), 0.0, "{text}");
        }
        for text in [
            "I just planted 8 trees",
            "We used the garden last year",
            "我昨天种了三棵树",
            "We bought 4 boxes. What if they are too small?",
            "I was wondering if you could help. I saw “Orbits” last week.",
            "If we leave now, could we see it? I visited “The Observatory” yesterday.",
        ] {
            assert!(
                Report::parse(text, true).weight(true, 3.0)
                    > Report::parse(text, false).weight(false, 3.0)
            );
        }
    }
}
