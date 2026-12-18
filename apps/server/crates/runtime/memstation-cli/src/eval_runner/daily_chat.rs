//! Parse and validate a daily chat snapshot before sampling or performing I/O.
use super::{
    PipelineQuestion, PipelineSample, PipelineSession, PipelineTurn, safe_pipeline_id, sha256_str,
};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, Timelike, Utc};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Deserialize)]
struct DailyChatDatasetRaw {
    schema: String,
    #[serde(default)]
    split: String,
    #[serde(default)]
    samples: Vec<DailyChatSampleRaw>,
}

#[derive(Debug, Deserialize)]
struct DailyChatSampleRaw {
    id: String,
    language: String,
    scene: String,
    #[serde(default)]
    owner_speaker: String,
    #[serde(default)]
    source_languages: Vec<String>,
    #[serde(default)]
    sessions: Vec<DailyChatSessionRaw>,
    #[serde(default)]
    questions: Vec<DailyChatQuestionRaw>,
}

#[derive(Debug, Deserialize)]
struct DailyChatSessionRaw {
    id: String,
    at: String,
    #[serde(default)]
    turns: Vec<DailyChatTurnRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DailyChatTurnRaw {
    id: String,
    role: String,
    speaker: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct DailyChatQuestionRaw {
    id: String,
    asked_at: String,
    #[serde(default)]
    asked_by: String,
    language: String,
    axis: String,
    #[serde(default)]
    skills: Vec<String>,
    query: String,
    answer: String,
    #[serde(default)]
    evidence: Vec<String>,
}

const DAILY_CHAT_AXES: [&str; 5] = ["time", "person", "event", "fact", "abstention"];

fn display_time(at: &DateTime<FixedOffset>) -> String {
    // Don't collapse different events onto the same clock reading.
    let format = if at.second() == 0 && at.nanosecond() == 0 {
        "%A, %-d %B %Y, %H:%M (UTC%:z)"
    } else {
        "%A, %-d %B %Y, %H:%M:%S%.f (UTC%:z)"
    };
    at.format(format).to_string()
}

fn distinct_names(names: &[String]) -> bool {
    let mut seen = HashSet::new();
    names
        .iter()
        .all(|name| !name.trim().is_empty() && seen.insert(name.trim()))
}

pub(super) fn load(
    raw: &[u8],
    sample_id_filter: &str,
    per_category: usize,
) -> Result<Vec<PipelineSample>> {
    let ds: DailyChatDatasetRaw =
        serde_json::from_slice(raw).context("parse daily-chat dataset JSON")?;
    if ds.schema != "memstation-daily-chat-v1" {
        bail!("daily-chat schema must be memstation-daily-chat-v1");
    }
    if ds.split.trim().is_empty() || ds.samples.is_empty() {
        bail!("daily-chat dataset requires split and samples");
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in ds.samples {
        if !safe_pipeline_id(&s.id) || !seen.insert(s.id.clone()) {
            bail!("invalid or duplicate sample id {:?}", s.id);
        }
        if s.questions.is_empty() || s.language.trim().is_empty() || s.scene.trim().is_empty() {
            bail!(
                "{}: sample requires a language, a scene and questions",
                s.id
            );
        }
        if !distinct_names(&s.source_languages)
            || (s.language == "mixed" && s.source_languages.len() < 2)
        {
            bail!("{}: invalid source languages", s.id);
        }
        let mut sessions = Vec::new();
        let mut turns_by_id = HashSet::new();
        let mut last_at: Option<DateTime<Utc>> = None;
        let mut session_ids = HashSet::new();
        for sess in s.sessions {
            if !safe_pipeline_id(&sess.id) || !session_ids.insert(sess.id.clone()) {
                bail!("invalid or duplicate session id");
            }
            let parsed = DateTime::parse_from_rfc3339(&sess.at)
                .with_context(|| format!("{} session {}", s.id, sess.id))?;
            let at_utc = parsed.with_timezone(&Utc);
            if let Some(prev) = last_at
                && at_utc <= prev
            {
                bail!("{}: sessions must be strictly chronological", s.id);
            }
            last_at = Some(at_utc);
            let date_str = display_time(&parsed);
            let mut turns = Vec::new();
            for t in sess.turns {
                if !matches!(t.role.as_str(), "user" | "assistant")
                    || t.id.trim().is_empty()
                    || t.speaker.trim().is_empty()
                    || t.text.trim().is_empty()
                    || !turns_by_id.insert(t.id.clone())
                {
                    bail!("{}: invalid or duplicate turn {:?}", s.id, t.id);
                }
                turns.push(PipelineTurn {
                    ref_id: t.id,
                    role: t.role,
                    speaker: t.speaker.clone(),
                    rendered_text: format!(
                        "[Conversation date: {date_str}] [Speaker: {}] {}",
                        t.speaker, t.text
                    ),
                });
            }
            if turns.is_empty() {
                bail!("{}: empty session {}", s.id, sess.id);
            }
            sessions.push(PipelineSession {
                id: sess.id,
                date: date_str,
                at: parsed,
                turns,
            });
        }
        let last_session_at = last_at.ok_or_else(|| anyhow!("{}: no sessions", s.id))?;
        let mut questions = Vec::new();
        let mut seen_q = HashSet::new();
        for q in s.questions {
            let asked = DateTime::parse_from_rfc3339(&q.asked_at)
                .with_context(|| format!("{} question {}", s.id, q.id))?;
            if asked.with_timezone(&Utc) <= last_session_at {
                bail!("{}.{}: asked_at must follow final session", s.id, q.id);
            }
            let axis_idx = DAILY_CHAT_AXES
                .iter()
                .position(|a| *a == q.axis)
                .ok_or_else(|| anyhow!("unknown daily-chat axis {:?}", q.axis))?;
            let qid = format!("{}.{}", s.id, q.id);
            if !safe_pipeline_id(&q.id) || !seen_q.insert(qid.clone()) {
                bail!("invalid or duplicate question {qid}");
            }
            if q.query.trim().is_empty()
                || q.answer.trim().is_empty()
                || q.language.trim().is_empty()
                || !distinct_names(&q.skills)
            {
                bail!("{qid}: invalid question, answer, language or skill labels");
            }
            if s.scene == "assistant_1on1"
                && (q.asked_by.trim().is_empty() || q.asked_by != s.owner_speaker)
            {
                bail!("{qid}: personal chat question must be asked by the owner");
            }
            // Validate labels solely for scoring. Keep the original sequence and
            // reject foreign or duplicate references before either sampling step.
            if (q.axis != "abstention" && q.evidence.is_empty())
                || !distinct_names(&q.evidence)
                || q.evidence.iter().any(|id| !turns_by_id.contains(id))
            {
                bail!("{qid}: missing, duplicate or unknown evidence turn");
            }
            questions.push(PipelineQuestion {
                id: qid,
                query: q.query,
                answer: q.answer,
                category: (axis_idx + 1) as i32,
                evidence: q.evidence,
                asked_at: display_time(&asked),
                asked_by: q.asked_by,
                language: q.language,
                axis: q.axis,
                skills: q.skills,
            });
        }

        if !sample_id_filter.is_empty() && s.id != sample_id_filter {
            continue;
        }
        if per_category > 0 {
            questions.sort_by_key(|a| sha256_str(&a.id));
            let mut counts: HashMap<i32, usize> = HashMap::new();
            let mut selected = Vec::new();
            for q in questions {
                let entry = counts.entry(q.category).or_insert(0);
                if *entry < per_category {
                    *entry += 1;
                    selected.push(q);
                }
            }
            questions = selected;
        }
        questions.sort_by(|a, b| a.id.cmp(&b.id));
        out.push(PipelineSample {
            id: s.id,
            sessions,
            questions,
        });
    }
    if out.is_empty() {
        bail!("no matching daily-chat samples");
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}
