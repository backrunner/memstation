//! One policy for reader and grader retries. Neither a plausible partial
//! answer nor a syntactically valid partial verdict is a completed result.
use super::*;

pub(super) fn judge_budget(config: &ModelEndpointConfig) -> i32 {
    4096.min(config.max_output_tokens)
}

struct Outcome<T> {
    value: T,
    raw: String,
    usage: UsageRecord,
    model: String,
    attempts: usize,
    error: Option<String>,
}

async fn complete<T: Default>(
    client: &reqwest::Client,
    config: &ModelEndpointConfig,
    instruction: &str,
    input: &str,
    mut limit: i32,
    structured: bool,
    decode: impl Fn(&str) -> Result<T>,
) -> Outcome<T> {
    let mut outcome = Outcome {
        value: T::default(),
        raw: String::new(),
        usage: UsageRecord::default(),
        model: String::new(),
        attempts: 0,
        error: None,
    };
    if !(1..=config.max_output_tokens).contains(&limit) {
        outcome.error = Some("initial output budget exceeds role limits".into());
        return outcome;
    }
    for attempt in 1..=2 {
        outcome.attempts = attempt;
        let reply =
            call_openai_chat(client, config, Some(instruction), input, limit, structured).await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                outcome.error = Some(error.to_string());
                break;
            }
        };
        outcome.usage.merge(&reply.usage);
        outcome.raw = reply.content;
        let changed = attempt > 1 && reply.model != outcome.model;
        outcome.model = reply.model;
        if outcome.model.trim().is_empty() || changed {
            outcome.error = Some("missing or inconsistent upstream model identity".into());
            break;
        }
        match reply.finish_reason.as_str() {
            "stop" => match decode(&outcome.raw) {
                Ok(value) => outcome.value = value,
                Err(_) if attempt == 1 => continue,
                Err(error) => outcome.error = Some(error.to_string()),
            },
            "length" if attempt == 1 && limit < config.max_output_tokens => {
                limit = config.max_output_tokens;
                continue;
            }
            "length" => outcome.error = Some("model output truncated".into()),
            _ => outcome.error = Some("model did not finish normally".into()),
        }
        break;
    }
    outcome
}

pub(super) async fn call_pipeline_reader(
    client: &reqwest::Client,
    cfg: &ModelEndpointConfig,
    policy: &str,
    instruction: &str,
    payload: &Value,
    budget_tokens: i32,
) -> (String, String, UsageRecord, String, usize, Option<String>) {
    let result = complete(
        client,
        cfg,
        instruction,
        &payload.to_string(),
        budget_tokens,
        false,
        |raw| {
            if raw.trim().is_empty() {
                bail!("empty reader answer");
            }
            pipeline_final_answer(policy, raw)
        },
    )
    .await;
    (
        result.raw,
        result.value,
        result.usage,
        result.model,
        result.attempts,
        result.error,
    )
}

pub(super) async fn call_pipeline_judge(
    client: &reqwest::Client,
    cfg: &ModelEndpointConfig,
    instruction: &str,
    input_str: &str,
) -> (
    bool,
    String,
    String,
    UsageRecord,
    String,
    usize,
    Option<String>,
) {
    let result = complete(
        client,
        cfg,
        instruction,
        input_str,
        judge_budget(cfg),
        true,
        decode_pipeline_judgment,
    )
    .await;
    (
        result.value.0,
        result.value.1,
        result.raw,
        result.usage,
        result.model,
        result.attempts,
        result.error,
    )
}
