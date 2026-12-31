//! Exercise the same wire adapter used by the reader and judge. Partial
//! output can look complete, including well-formed JSON and a final answer.
use super::*;
use axum::{Json, Router, extract::State, routing::post};
use std::sync::Mutex;

type Reply = (&'static str, &'static str, Option<&'static str>);

struct Script {
    replies: std::collections::VecDeque<Reply>,
    budgets: Vec<i32>,
}

async fn complete(State(script): State<Arc<Mutex<Script>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut state = script.lock().unwrap();
    state
        .budgets
        .push(req["max_tokens"].as_i64().unwrap() as i32);
    let (reason, content, model) = state.replies.pop_front().expect("undeclared retry");
    Json(json!({
        "model":model,
        "choices":[{"message":{"content":content},"finish_reason":reason}],
        "usage":{"prompt_tokens":7,"prompt_cache_hit_tokens":4,"prompt_cache_miss_tokens":3,"completion_tokens":3,"total_tokens":10}
    }))
}

async fn exercise(
    judge: bool,
    cap: i32,
    replies: &[(&'static str, &'static str)],
    expected: &[i32],
    success: bool,
) {
    let responses: Vec<_> = replies
        .iter()
        .map(|&(finish, text)| (finish, text, Some("upstream-revision")))
        .collect();
    exercise_models(judge, cap, &responses, expected, success).await;
}

async fn exercise_models(
    judge: bool,
    cap: i32,
    replies: &[Reply],
    expected: &[i32],
    success: bool,
) {
    let state = Arc::new(Mutex::new(Script {
        replies: replies.iter().copied().collect(),
        budgets: Vec::new(),
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = ModelEndpointConfig {
        model: "loopback".into(),
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        timeout: Duration::from_secs(3),
        max_output_tokens: cap,
        ..Default::default()
    };
    let api = Router::new()
        .route("/chat/completions", post(complete))
        .with_state(Arc::clone(&state));
    let stub = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let (accepted, raw, usage, attempts, err) = if judge {
        let (correct, _, raw, usage, _, attempts, err) =
            call_pipeline_judge(&client, &cfg, "score", "{}").await;
        (correct, raw, usage, attempts, err)
    } else {
        let (raw, answer, usage, _, attempts, err) =
            call_pipeline_reader(&client, &cfg, "baseline", "read", &json!({}), 64).await;
        (!answer.is_empty(), raw, usage, attempts, err)
    };
    stub.abort();
    let state = state.lock().unwrap();
    assert_eq!(accepted, success);
    assert_eq!(raw, replies.last().unwrap().1);
    assert_eq!(err.is_none(), success);
    assert_eq!(attempts, expected.len());
    assert_eq!(usage.cached_input_tokens, 4 * expected.len() as i32);
    assert_eq!(usage.input_tokens, 7 * expected.len() as i32);
    assert_eq!(usage.total_tokens, 10 * expected.len() as i32);
    assert_eq!(state.budgets, expected);
    assert!(state.replies.is_empty());
}

const VERDICT: &str = r#"{"correct":true,"reason":"supported"}"#;

#[tokio::test]
async fn partial_or_blocked_text_never_scores_even_when_parseable() {
    for finish in ["length", "content_filter", "tool_calls", ""] {
        exercise(false, 64, &[(finish, "yes")], &[64], false).await;
    }
}

#[tokio::test]
async fn parseable_partial_verdict_cannot_turn_into_a_win() {
    for finish in ["length", "content_filter", "tool_calls", ""] {
        exercise(true, 128, &[(finish, VERDICT)], &[128], false).await;
    }
}

#[tokio::test]
async fn reader_retries_respect_both_limits_and_keep_usage() {
    exercise(
        false,
        320,
        &[("length", "yes"), ("length", "yes")],
        &[64, 320],
        false,
    )
    .await;
    exercise(
        false,
        320,
        &[("length", "yes"), ("stop", "no")],
        &[64, 320],
        true,
    )
    .await;
    exercise(false, 320, &[("stop", ""), ("stop", "no")], &[64, 64], true).await;
}

#[tokio::test]
async fn judge_respects_its_own_ceiling_including_recovery() {
    exercise(
        true,
        128,
        &[("stop", "{}"), ("stop", VERDICT)],
        &[128, 128],
        true,
    )
    .await;
    exercise(
        true,
        8192,
        &[("length", VERDICT), ("stop", VERDICT)],
        &[4096, 8192],
        true,
    )
    .await;
    exercise(
        true,
        8192,
        &[("length", VERDICT), ("length", VERDICT)],
        &[4096, 8192],
        false,
    )
    .await;
}

#[tokio::test]
async fn missing_or_changing_reported_models_fail_without_losing_usage() {
    for model in [None, Some("  ")] {
        exercise_models(false, 64, &[("stop", "yes", model)], &[64], false).await;
        exercise_models(true, 128, &[("stop", VERDICT, model)], &[128], false).await;
    }
    exercise_models(
        false,
        320,
        &[
            ("length", "yes", Some("first")),
            ("stop", "no", Some("second")),
        ],
        &[64, 320],
        false,
    )
    .await;
}
