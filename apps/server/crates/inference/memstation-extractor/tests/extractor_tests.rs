use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ndarray::{Array3, Array4};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use memstation_extractor::{
    ACTIONS, AsyncSpanExtractor, BACKEND_GLINER, ClassificationResult, ExtractRequest,
    ExtractResponse, ExtractionPurpose, ExtractorError, ExtractorState, GlinerConfig,
    GlinerOnnxExtractor, HEADER_TIMEOUT_MS, HealthResponse, HttpConfig, InProcessExtractor,
    InferenceGate, LABELS, MAX_BODY, MAX_SPANS, MAX_WINDOW_CHARS, MAX_WINDOWS, MockSpanExtractor,
    Observation, PROTOCOL_VERSION, RawSpan, SpanExtractor, Splitter, build_router, classification,
    classify_action, code_sha256, decode_action_logits, decode_span_logits, encode_gliner_inputs,
    extract_request, is_valid_hf_revision, normalize_spans, split_words,
    validate_query_timeout_header, validate_request, validate_token, verify_bearer_token,
};

// ---------------------------------------------------------------------------
// Helpers for HTTP over real loopback TCP (testing framing, headers, cancels)
// ---------------------------------------------------------------------------

struct RawHttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn spawn_test_server(
    extractor: Arc<dyn SpanExtractor>,
    config: HttpConfig,
) -> (
    std::net::SocketAddr,
    Arc<InferenceGate>,
    tokio::task::JoinHandle<()>,
) {
    let state = ExtractorState::new(extractor, config).expect("valid HTTP config");
    let gate = Arc::clone(state.gate());
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let app = build_router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, gate, handle)
}

async fn send_raw_http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawHttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect test server");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    let mut has_cl = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_cl = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() && !has_cl {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");

    let _ = stream.write_all(req.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.flush().await;

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..split]);
                    if let Some(cl) = head.split("\r\n").find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    }) && raw.len() >= split + 4 + cl
                    {
                        break;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {
                break;
            }
            Err(err) => panic!("read response: {err:?}"),
        }
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = String::from_utf8_lossy(&raw[..split]);
    let resp_body = raw[split + 4..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");

    let mut resp_headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    RawHttpResponse {
        status,
        headers: resp_headers,
        body: resp_body,
    }
}

fn default_mock() -> Arc<MockSpanExtractor> {
    Arc::new(MockSpanExtractor::new("model", "pinned", "char"))
}

fn make_request_json(model: &str, revision: &str, splitter: &str, texts: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&ExtractRequest {
        version: PROTOCOL_VERSION,
        model: model.to_string(),
        revision: revision.to_string(),
        splitter: splitter.to_string(),
        texts: texts.iter().map(|s| (*s).to_string()).collect(),
    })
    .expect("serialize request")
}

// ---------------------------------------------------------------------------
// 1. Span normalization & classification parity tests (from test_server.py)
// ---------------------------------------------------------------------------

#[test]
fn test_constants_parity() {
    assert_eq!(
        LABELS,
        [
            "person",
            "organization",
            "location",
            "project",
            "date",
            "time",
            "preference",
            "task",
            "event"
        ]
    );
    assert_eq!(
        ACTIONS,
        [
            "requires semantic interpretation",
            "direct source mentions only"
        ]
    );
    assert_eq!(MAX_BODY, 1 << 20);
    assert_eq!(MAX_SPANS, 64);
    assert_eq!(MAX_WINDOWS, 256);
    assert_eq!(MAX_WINDOW_CHARS, 512);
    assert_eq!(BACKEND_GLINER, "gliner");
}

#[test]
fn test_entity_at_end_of_unpunctuated_text_stays_grounded() {
    let text = "Alice met Bob in Paris";
    let spans = normalize_spans(
        text,
        [("location", vec![RawSpan::new(17, 23, "Paris.", 0.9)])],
    )
    .expect("normalize trailing GLiNER period");
    assert_eq!(spans.len(), 1);
    assert_eq!(
        (spans[0].start, spans[0].end, spans[0].text.as_str()),
        (17, 22, "Paris")
    );
    let slice: String = text.chars().skip(17).take(5).collect();
    assert_eq!(slice, "Paris");
}

#[test]
fn test_sentence_punctuation_is_not_part_of_a_name() {
    let spans = normalize_spans(
        "With Sam.",
        [("person", vec![RawSpan::new(5, 9, "Sam.", 0.9)])],
    )
    .expect("strip sentence punctuation");
    assert_eq!(spans[0].text, "Sam");
    assert_eq!(spans[0].start, 5);
    assert_eq!(spans[0].end, 8);

    // Multiple trailing punctuation characters stripped
    let multi = normalize_spans(
        "Meet Sam?!,.;:",
        [("person", vec![RawSpan::new(5, 14, "Sam?!,.;:", 0.85)])],
    )
    .expect("strip multiple trailing punctuation");
    assert_eq!(multi[0].text, "Sam");
    assert_eq!(multi[0].end, 8);

    // Pure punctuation keeps original span when trimmed is empty (matches Python `if trimmed:`)
    let pure_punct = normalize_spans("...", [("event", vec![RawSpan::new(0, 3, "...", 0.5)])])
        .expect("preserve all-punctuation span");
    assert_eq!(pure_punct[0].text, "...");
    assert_eq!(pure_punct[0].end, 3);
}

#[test]
fn test_span_beyond_the_source_is_still_rejected() {
    let err = normalize_spans(
        "Paris",
        [("location", vec![RawSpan::new(0, 9, "Paris and", 0.9)])],
    )
    .unwrap_err();
    assert!(matches!(err, ExtractorError::InvalidSpan(_)));

    // Off-by-one with non-period character is rejected (only GLiNER '.' gets adjusted)
    let err = normalize_spans(
        "Paris",
        [("location", vec![RawSpan::new(0, 6, "Paris!", 0.9)])],
    )
    .unwrap_err();
    assert!(matches!(err, ExtractorError::InvalidSpan(_)));
}

#[test]
fn test_repeated_unicode_span() {
    let text = "😀小林和小林";
    let valid = RawSpan::new(4, 6, "小林", 0.9);
    let spans =
        normalize_spans(text, [("person", vec![valid.clone()])]).expect("valid unicode span");
    assert_eq!(spans[0].start, 4);
    assert_eq!(spans[0].end, 6);
    assert_eq!(spans[0].text, "小林");

    // Unicode unpunctuated text with GLiNER trailing period
    let trailing_unicode = normalize_spans(
        "😀小林",
        [("person", vec![RawSpan::new(1, 4, "小林.", 0.95)])],
    )
    .expect("unicode trailing period");
    assert_eq!(
        (
            trailing_unicode[0].start,
            trailing_unicode[0].end,
            trailing_unicode[0].text.as_str()
        ),
        (1, 3, "小林")
    );

    // Wrong start, out-of-bounds end, negative start, reversed offsets, NaN/Inf/out-of-range confidence
    let bad_cases = [
        RawSpan::new(0, 6, "小林", 0.9),
        RawSpan::new(4, 99, "小林", 0.9),
        RawSpan::new(-1, 2, "小林", 0.9),
        RawSpan::new(4, 4, "", 0.9),
        RawSpan::new(4, 6, "小林", f64::NAN),
        RawSpan::new(4, 6, "小林", f64::INFINITY),
        RawSpan::new(4, 6, "小林", f64::NEG_INFINITY),
        RawSpan::new(4, 6, "小林", -0.01),
        RawSpan::new(4, 6, "小林", 1.01),
    ];
    for bad in bad_cases {
        assert!(
            normalize_spans(text, [("person", vec![bad])]).is_err(),
            "expected invalid span to fail"
        );
    }
}

#[test]
fn test_normalize_spans_unknown_labels_probability_and_budget_overflow() {
    // Unknown labels are silently skipped and do not consume span budget.
    let mut ignored = Vec::new();
    for _ in 0..100 {
        ignored.push(RawSpan::new(0, 1, "a", 0.9));
    }
    let spans = normalize_spans(
        "Alice",
        [
            ("unknown_label", ignored),
            (
                "person",
                vec![RawSpan::with_probability(0, 5, "Alice", 0.77)],
            ),
        ],
    )
    .expect("ignore unknown label and use probability fallback");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].confidence, 0.77);

    // Exactly 64 spans succeeds.
    let ok_64: Vec<RawSpan> = (0..MAX_SPANS)
        .map(|_| RawSpan::new(0, 1, "a", 0.8))
        .collect();
    assert_eq!(
        normalize_spans("a", [("person", ok_64)])
            .expect("64 spans within budget")
            .len(),
        64
    );

    // 65 spans fails with SpanBudgetExceeded.
    let over_65: Vec<RawSpan> = (0..=MAX_SPANS)
        .map(|_| RawSpan::new(0, 1, "a", 0.8))
        .collect();
    let err = normalize_spans("a", [("person", over_65)]).unwrap_err();
    assert!(matches!(
        err,
        ExtractorError::SpanBudgetExceeded { count: 65, max: 64 }
    ));
}

#[test]
fn test_classifier_is_not_entity_presence() {
    assert!(
        (classification(&ClassificationResult::new(ACTIONS[0], 0.9)).unwrap() - 0.9).abs() < 1e-12
    );
    assert!(
        (classification(&ClassificationResult::new(ACTIONS[1], 0.9)).unwrap() - 0.1).abs() < 1e-12
    );
    assert!((classify_action(ACTIONS[0], 0.0).unwrap() - 0.0).abs() < 1e-12);
    assert!((classify_action(ACTIONS[1], 0.0).unwrap() - 1.0).abs() < 1e-12);

    assert!(classification(&ClassificationResult::new("invented label", 0.9)).is_err());
    assert!(classify_action(ACTIONS[0], f64::NAN).is_err());
    assert!(classify_action(ACTIONS[0], f64::INFINITY).is_err());
    assert!(classify_action(ACTIONS[0], -0.1).is_err());
    assert!(classify_action(ACTIONS[0], 1.1).is_err());
}

#[test]
fn test_identity_and_budget() {
    let mock = default_mock();
    let base = ExtractRequest {
        version: 1,
        model: "model".to_string(),
        revision: "pinned".to_string(),
        splitter: "char".to_string(),
        texts: vec!["中文".to_string()],
    };
    let resp =
        extract_request(&base, mock.as_ref(), ExtractionPurpose::Source).expect("valid request");
    assert_eq!(resp.observations[0].needs_semantic, 0.9);
    assert!(resp.observations[0].supported);

    // Mismatched revision / model / splitter / version
    let mut bad_rev = base.clone();
    bad_rev.revision = "moving".to_string();
    assert!(extract_request(&bad_rev, mock.as_ref(), ExtractionPurpose::Source).is_err());

    let mut bad_ver = base.clone();
    bad_ver.version = 2;
    assert!(extract_request(&bad_ver, mock.as_ref(), ExtractionPurpose::Source).is_err());

    // Unknown field rejected by serde(deny_unknown_fields)
    let extra_json = r#"{"version":1,"model":"model","revision":"pinned","splitter":"char","texts":["中文"],"extra":1}"#;
    assert!(serde_json::from_str::<ExtractRequest>(extra_json).is_err());

    // Text length > 512 chars rejected (and 512 Unicode chars accepted!)
    let mut exact_512 = base.clone();
    exact_512.texts = vec!["中".repeat(MAX_WINDOW_CHARS)];
    assert!(validate_request(&exact_512, &mock.identity(), ExtractionPurpose::Source).is_ok());

    let mut over_512 = base.clone();
    over_512.texts = vec!["a".repeat(MAX_WINDOW_CHARS + 1)];
    assert!(extract_request(&over_512, mock.as_ref(), ExtractionPurpose::Source).is_err());

    // Empty window rejected
    let mut empty_text = base.clone();
    empty_text.texts = vec![String::new()];
    assert!(extract_request(&empty_text, mock.as_ref(), ExtractionPurpose::Source).is_err());

    // > 256 windows rejected
    let mut too_many = base.clone();
    too_many.texts = vec!["x".to_string(); MAX_WINDOWS + 1];
    assert!(extract_request(&too_many, mock.as_ref(), ExtractionPurpose::Source).is_err());
}

#[test]
fn test_purpose_splitter_revision_token_and_timeout_validators() {
    assert_eq!(
        "source".parse::<ExtractionPurpose>().unwrap(),
        ExtractionPurpose::Source
    );
    assert_eq!(
        "query".parse::<ExtractionPurpose>().unwrap(),
        ExtractionPurpose::Query
    );
    assert!("other".parse::<ExtractionPurpose>().is_err());

    assert_eq!("char".parse::<Splitter>().unwrap(), Splitter::Char);
    assert_eq!(
        "whitespace".parse::<Splitter>().unwrap(),
        Splitter::Whitespace
    );
    assert!("bpe".parse::<Splitter>().is_err());

    assert!(is_valid_hf_revision(
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee3"
    ));
    assert!(!is_valid_hf_revision("main"));
    assert!(!is_valid_hf_revision(
        "CF5593A5D45E3BBF204B9DF621B13B1C0CF25EE3"
    ));
    assert!(!is_valid_hf_revision(
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee"
    )); // 39 chars
    assert!(!is_valid_hf_revision(
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee30"
    )); // 41 chars

    assert!(validate_token("secret-token").is_ok());
    assert!(validate_token("").is_err());
    assert!(validate_token("bad\ntoken").is_err());
    assert!(validate_token("bad\rtoken").is_err());

    assert!(verify_bearer_token(
        Some("Bearer secret-token"),
        "secret-token"
    ));
    assert!(!verify_bearer_token(
        Some("Bearer wrong-token"),
        "secret-token"
    ));
    assert!(!verify_bearer_token(
        Some("bearer secret-token"),
        "secret-token"
    ));
    assert!(!verify_bearer_token(None, "secret-token"));

    assert_eq!(validate_query_timeout_header("1").unwrap(), 1);
    assert_eq!(validate_query_timeout_header("200").unwrap(), 200);
    assert_eq!(validate_query_timeout_header("5000").unwrap(), 5000);
    for invalid in ["", "-1", "0", "5001", "nan", "00001", "200ms"] {
        assert!(
            validate_query_timeout_header(invalid).is_err(),
            "expected {invalid:?} to fail"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. InferenceGate concurrency tests (exact parity with test_server.py)
// ---------------------------------------------------------------------------

#[test]
fn test_query_goes_ahead_of_queued_source_batches() {
    let gate = Arc::new(InferenceGate::new(8));
    assert!(gate.acquire(Duration::ZERO, false));
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let g1 = Arc::clone(&gate);
    let o1 = Arc::clone(&order);
    let source = std::thread::spawn(move || {
        if g1.acquire(Duration::from_secs(2), false) {
            o1.lock().unwrap().push("source");
            g1.release();
        }
    });
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 1));

    let g2 = Arc::clone(&gate);
    let o2 = Arc::clone(&order);
    let query = std::thread::spawn(move || {
        if g2.acquire(Duration::from_secs(2), true) {
            o2.lock().unwrap().push("query");
            g2.release();
        }
    });
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 2));

    gate.release();
    source.join().unwrap();
    query.join().unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["query", "source"]);
}

#[test]
fn test_queue_timeout_does_not_leak_capacity() {
    let gate = InferenceGate::new(1);
    assert!(gate.acquire(Duration::ZERO, false));
    assert!(!gate.acquire(Duration::from_millis(10), false));
    assert_eq!(gate.waiters_len(), 0);
    gate.release();
    assert!(gate.acquire(Duration::ZERO, false));
    gate.release();
}

#[test]
fn test_fifo_prevents_new_queries_from_overtaking_waiting_sources() {
    let gate = Arc::new(InferenceGate::new(2));
    assert!(gate.acquire(Duration::ZERO, false));
    let admitted = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let mut threads = Vec::new();
    for (idx, name) in ["first", "second"].into_iter().enumerate() {
        let g = Arc::clone(&gate);
        let a = Arc::clone(&admitted);
        threads.push(std::thread::spawn(move || {
            assert!(g.acquire(Duration::from_secs(2), false));
            a.lock().unwrap().push(name);
            g.release();
        }));
        assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == idx + 1));
    }

    assert!(!gate.acquire(Duration::ZERO, false));
    gate.release();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(*admitted.lock().unwrap(), vec!["first", "second"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_async_dropped_waiter_wakes_next_without_leaking_capacity() {
    let gate = Arc::new(InferenceGate::new(2));
    let initial = gate
        .acquire_async(Duration::ZERO, false)
        .await
        .expect("initial slot");

    let g1 = Arc::clone(&gate);
    let cancelled = tokio::spawn(async move {
        let _permit = g1.acquire_async(Duration::from_secs(5), true).await;
    });
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 1));

    let g2 = Arc::clone(&gate);
    let survivor = tokio::spawn(async move {
        let permit = g2
            .acquire_async(Duration::from_secs(2), false)
            .await
            .expect("survivor should acquire");
        drop(permit);
    });
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 2));

    cancelled.abort();
    let _ = cancelled.await;
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 1));

    drop(initial);
    survivor.await.expect("survivor completed");
    assert!(!gate.is_active());
    assert_eq!(gate.waiters_len(), 0);
}

// ---------------------------------------------------------------------------
// 3. InProcessExtractor & MockSpanExtractor direct invocation tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_in_process_extractor_direct_and_query_skips_routing() {
    let mock = Arc::new(
        MockSpanExtractor::new("model", "pinned", "char")
            .with_needs_semantic(0.82)
            .with_entity("project", "MemStation", 0.95)
            .with_entity("person", "小林", 0.9),
    );
    let in_proc = InProcessExtractor::with_defaults(mock);

    let src = in_proc
        .extract_async("😀小林 builds MemStation.", ExtractionPurpose::Source)
        .await
        .expect("in-process source extraction");
    assert_eq!(src.needs_semantic, 0.82);
    assert!(src.supported);
    assert_eq!(src.spans.len(), 2);
    assert_eq!(
        src.spans
            .iter()
            .find(|s| s.label == "person")
            .unwrap()
            .start,
        1
    );
    assert_eq!(
        src.spans.iter().find(|s| s.label == "person").unwrap().end,
        3
    );
    assert_eq!(
        src.spans
            .iter()
            .find(|s| s.label == "project")
            .unwrap()
            .text,
        "MemStation"
    );

    let qry = in_proc
        .extract_async("MemStation", ExtractionPurpose::Query)
        .await
        .expect("in-process query extraction");
    assert_eq!(qry.needs_semantic, 0.0);
    assert_eq!(qry.spans.len(), 1);
    assert_eq!(qry.spans[0].text, "MemStation");
}

// ---------------------------------------------------------------------------
// 4. Standalone Axum HTTP server tests (exact parity with test_server.py)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_readiness_reports_the_code_this_process_loaded() {
    let (addr, _gate, handle) =
        spawn_test_server(default_mock(), HttpConfig::new("token").unwrap()).await;

    // Verify SHA-256 matches actual source files on disk.
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut hasher = Sha256::new();
    for file in [
        "lib.rs",
        "error.rs",
        "types.rs",
        "normalize.rs",
        "gate.rs",
        "extractor.rs",
        "gliner.rs",
        "http.rs",
    ] {
        let bytes = std::fs::read(src_dir.join(file)).expect("read crate source");
        hasher.update(&bytes);
    }
    let expected_sha = hex::encode(hasher.finalize());
    assert_eq!(code_sha256(), expected_sha);

    for path in ["/health/ready", "/health"] {
        let resp = send_raw_http(addr, "GET", path, &[], &[]).await;
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let parsed: HealthResponse = serde_json::from_slice(&resp.body).expect("health json");
        assert!(parsed.ready);
        assert_eq!(parsed.status, "ok");
        assert_eq!(parsed.backend, BACKEND_GLINER);
        assert_eq!(parsed.model, "model");
        assert_eq!(parsed.revision, "pinned");
        assert_eq!(parsed.splitter, "char");
        assert_eq!(parsed.code_sha256, expected_sha);
    }

    // Unknown GET returns 404 with ready: false and code_sha256
    let unknown_get = send_raw_http(addr, "GET", "/unknown", &[], &[]).await;
    assert_eq!(unknown_get.status, 404);
    let val: serde_json::Value = serde_json::from_slice(&unknown_get.body).unwrap();
    assert_eq!(val["ready"], false);
    assert_eq!(val["code_sha256"], expected_sha);

    // Unknown POST returns 404 {"error": "not_found"}
    let unknown_post = send_raw_http(addr, "POST", "/unknown", &[], &[]).await;
    assert_eq!(unknown_post.status, 404);
    let val: serde_json::Value = serde_json::from_slice(&unknown_post.body).unwrap();
    assert_eq!(val["error"], "not_found");

    handle.abort();
}

#[tokio::test]
async fn test_auth_rejection_invalid_body_and_max_body_limit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let mock = Arc::new(
        MockSpanExtractor::new("model", "pinned", "char").with_handler(move |_t, _p| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(Observation {
                spans: vec![],
                needs_semantic: 0.5,
                supported: true,
            })
        }),
    );
    let (addr, _gate, handle) =
        spawn_test_server(mock, HttpConfig::new("secret-token").unwrap()).await;

    let valid_body = make_request_json("model", "pinned", "char", &["hello"]);

    // Missing / wrong auth -> 401
    for auth in [
        None,
        Some("Bearer wrong"),
        Some("Basic secret-token"),
        Some("bearer secret-token"),
    ] {
        let headers: Vec<(&str, &str)> = auth.into_iter().map(|v| ("Authorization", v)).collect();
        let resp = send_raw_http(addr, "POST", "/extract", &headers, &valid_body).await;
        assert_eq!(resp.status, 401);
        assert_eq!(
            resp.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let val: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(val["error"], "unauthorized");
    }

    // Empty body -> 400
    let empty_resp = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[
            ("Authorization", "Bearer secret-token"),
            ("Content-Length", "0"),
        ],
        &[],
    )
    .await;
    assert_eq!(empty_resp.status, 400);

    // Malformed JSON -> 400
    let bad_json = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer secret-token")],
        b"{not json",
    )
    .await;
    assert_eq!(bad_json.status, 400);

    // Extra field -> 400
    let extra_field = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer secret-token")],
        br#"{"version":1,"model":"model","revision":"pinned","splitter":"char","texts":["hi"],"extra":1}"#,
    )
    .await;
    assert_eq!(extra_field.status, 400);

    // Body exceeding MAX_BODY (1 MiB) -> 400
    let oversized = vec![b' '; MAX_BODY + 1];
    let over_resp = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer secret-token")],
        &oversized,
    )
    .await;
    assert_eq!(over_resp.status, 400);

    // Zero calls reached the encoder on any rejected request.
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Valid request succeeds -> 200
    let ok = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer secret-token")],
        &valid_body,
    )
    .await;
    assert_eq!(ok.status, 200);
    let parsed: ExtractResponse = serde_json::from_slice(&ok.body).unwrap();
    assert_eq!(parsed.observations.len(), 1);
    assert_eq!(parsed.observations[0].needs_semantic, 0.5);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_query_waits_through_brief_contention_without_extra_inference() {
    let calls = Arc::new(Mutex::new(Vec::<(String, ExtractionPurpose)>::new()));
    let calls_ref = Arc::clone(&calls);
    let mock = Arc::new(
        MockSpanExtractor::new("model", "pinned", "char").with_handler(move |text, purpose| {
            calls_ref.lock().unwrap().push((text.to_string(), purpose));
            Ok(Observation {
                spans: vec![],
                needs_semantic: if purpose == ExtractionPurpose::Source {
                    0.9
                } else {
                    0.0
                },
                supported: true,
            })
        }),
    );
    let (addr, gate, handle) = spawn_test_server(mock, HttpConfig::new("token").unwrap()).await;

    assert!(gate.acquire(Duration::ZERO, false));
    let body = make_request_json("model", "pinned", "char", &["person"]);

    // Invalid X-Memstation-Timeout-Ms headers rejected with 400 before queue admission.
    for timeout_ms in ["", "-1", "0", "5001", "nan"] {
        let resp = send_raw_http(
            addr,
            "POST",
            "/entities",
            &[
                ("Authorization", "Bearer token"),
                (HEADER_TIMEOUT_MS, timeout_ms),
            ],
            &body,
        )
        .await;
        assert_eq!(resp.status, 400, "timeout_ms={timeout_ms:?}");
    }
    assert!(calls.lock().unwrap().is_empty());

    // Valid query queues while gate is held, then succeeds on release.
    let body_clone = body.clone();
    let pending = tokio::spawn(async move {
        send_raw_http(
            addr,
            "POST",
            "/entities",
            &[
                ("Authorization", "Bearer token"),
                (HEADER_TIMEOUT_MS, "200"),
            ],
            &body_clone,
        )
        .await
    });
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 1));
    gate.release();
    let resp = pending.await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![("person".to_string(), ExtractionPurpose::Query)]
    );

    // Long contention remains bounded and must not run abandoned work.
    assert!(gate.acquire(Duration::ZERO, false));
    let start = Instant::now();
    let busy = send_raw_http(
        addr,
        "POST",
        "/entities",
        &[("Authorization", "Bearer token"), (HEADER_TIMEOUT_MS, "20")],
        &body,
    )
    .await;
    assert_eq!(busy.status, 503);
    assert_eq!(
        busy.headers.get("retry-after").map(String::as_str),
        Some("1")
    );
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(
        *calls.lock().unwrap(),
        vec![("person".to_string(), ExtractionPurpose::Query)]
    );
    assert_eq!(gate.waiters_len(), 0);

    gate.release();
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_source_waits_but_queries_and_overflow_fail_without_inference() {
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));

    let entered_ref = Arc::clone(&entered);
    let release_ref = Arc::clone(&release);
    let calls_ref = Arc::clone(&calls);

    let mock = Arc::new(
        MockSpanExtractor::new("model", "pinned", "char").with_handler(move |text, purpose| {
            calls_ref.lock().unwrap().push(text.to_string());
            if text == "first" {
                {
                    let mut flag = entered_ref.0.lock().unwrap();
                    *flag = true;
                    entered_ref.1.notify_all();
                }
                let mut rel = release_ref.0.lock().unwrap();
                let res = release_ref
                    .1
                    .wait_timeout_while(rel, Duration::from_secs(3), |r| !*r)
                    .unwrap();
                rel = res.0;
                if !*rel {
                    return Err(ExtractorError::Inference(
                        "test did not release encoder".into(),
                    ));
                }
            }
            Ok(Observation {
                spans: vec![],
                needs_semantic: if purpose == ExtractionPurpose::Source {
                    0.9
                } else {
                    0.0
                },
                supported: true,
            })
        }),
    );

    let cfg = HttpConfig::new("test-token")
        .unwrap()
        .with_source_wait(Duration::from_secs(2))
        .with_max_waiters(1);
    let (addr, gate, handle) = spawn_test_server(mock, cfg).await;

    let first = tokio::spawn(async move {
        let body = make_request_json("model", "pinned", "char", &["first"]);
        send_raw_http(
            addr,
            "POST",
            "/extract",
            &[("Authorization", "Bearer test-token")],
            &body,
        )
        .await
    });

    // Wait until "first" enters inference.
    {
        let guard = entered.0.lock().unwrap();
        let (flag, _) = entered
            .1
            .wait_timeout_while(guard, Duration::from_secs(2), |e| !*e)
            .unwrap();
        assert!(*flag, "first request never entered encoder");
    }

    // Queue "second" source request (fills max_waiters = 1).
    let second = tokio::spawn(async move {
        let body = make_request_json("model", "pinned", "char", &["second"]);
        send_raw_http(
            addr,
            "POST",
            "/extract",
            &[("Authorization", "Bearer test-token")],
            &body,
        )
        .await
    });
    assert!(gate.wait_for_state(Duration::from_secs(1), |_, w| w == 1));

    // Interactive query fails fast (503 + Retry-After: 1) when queue is full.
    let start = Instant::now();
    let q_body = make_request_json("model", "pinned", "char", &["query"]);
    let q_resp = send_raw_http(
        addr,
        "POST",
        "/entities",
        &[
            ("Authorization", "Bearer test-token"),
            (HEADER_TIMEOUT_MS, "200"),
        ],
        &q_body,
    )
    .await;
    assert_eq!(q_resp.status, 503);
    assert_eq!(
        q_resp.headers.get("retry-after").map(String::as_str),
        Some("1")
    );
    assert!(start.elapsed() < Duration::from_millis(500));

    // Overflow source request fails with 503 + Retry-After: 1.
    let overflow_body = make_request_json("model", "pinned", "char", &["overflow"]);
    let overflow_resp = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer test-token")],
        &overflow_body,
    )
    .await;
    assert_eq!(overflow_resp.status, 503);
    assert_eq!(
        overflow_resp.headers.get("retry-after").map(String::as_str),
        Some("1")
    );

    // Invalid request fails with 400 (no Retry-After) even while queue is full.
    let invalid_body = make_request_json("model", "wrong", "char", &["invalid"]);
    let invalid_resp = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer test-token")],
        &invalid_body,
    )
    .await;
    assert_eq!(invalid_resp.status, 400);
    assert!(!invalid_resp.headers.contains_key("retry-after"));

    assert!(!second.is_finished());

    // Release "first" -> both "first" and "second" succeed once in order.
    {
        let mut rel = release.0.lock().unwrap();
        *rel = true;
        release.1.notify_all();
    }
    let first_resp = first.await.unwrap();
    let second_resp = second.await.unwrap();
    assert_eq!(first_resp.status, 200);
    assert_eq!(second_resp.status, 200);
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["first".to_string(), "second".to_string()]
    );

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_disconnected_queued_requests_do_not_run_inference() {
    for path in ["/extract", "/entities"] {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_ref = Arc::clone(&calls);
        let mock = Arc::new(
            MockSpanExtractor::new("model", "pinned", "char").with_handler(move |text, _| {
                calls_ref.lock().unwrap().push(text.to_string());
                Ok(Observation {
                    spans: vec![],
                    needs_semantic: 0.9,
                    supported: true,
                })
            }),
        );

        let (addr, gate, handle) = spawn_test_server(mock, HttpConfig::new("token").unwrap()).await;
        assert!(gate.acquire(Duration::ZERO, false));

        // Open raw TCP connection, send request, wait until queued, then drop socket before release.
        let body = make_request_json("model", "pinned", "char", &["abandoned"]);
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let raw_req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer token\r\nX-Memstation-Timeout-Ms: 200\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();

        assert!(
            gate.wait_for_state(Duration::from_secs(1), |_, w| w == 1),
            "request for {path} did not enter queue"
        );

        // Close client TCP connection while queued.
        drop(stream);

        // Hyper notices the peer FIN and cancels the handler future, removing the waiter.
        assert!(
            gate.wait_for_state(Duration::from_secs(1), |_, w| w == 0),
            "disconnected waiter for {path} was not removed"
        );

        gate.release();
        assert!(gate.wait_for_state(Duration::from_secs(1), |active, w| !active && w == 0));
        assert!(
            calls.lock().unwrap().is_empty(),
            "disconnected request for {path} must not execute inference"
        );

        handle.abort();
    }
}

#[tokio::test]
async fn test_inference_error_returns_503_without_leaking_details() {
    let mock = Arc::new(
        MockSpanExtractor::new("model", "pinned", "char")
            .with_handler(|_, _| Err(ExtractorError::Inference("internal secret details".into()))),
    );
    let (addr, _gate, handle) = spawn_test_server(mock, HttpConfig::new("token").unwrap()).await;
    let body = make_request_json("model", "pinned", "char", &["text"]);
    let resp = send_raw_http(
        addr,
        "POST",
        "/extract",
        &[("Authorization", "Bearer token")],
        &body,
    )
    .await;
    assert_eq!(resp.status, 503);
    assert_eq!(
        String::from_utf8_lossy(&resp.body),
        r#"{"error":"inference_failed"}"#
    );
    handle.abort();
}

// ---------------------------------------------------------------------------
// 5. Pure-Rust GLiNER ONNX Runtime engine tests (real ort::Session execution!)
// ---------------------------------------------------------------------------

/// Minimal protobuf wire encoder for synthesizing valid opset-13 ONNX `ModelProto` bytes in tests.
mod onnx_pb {
    pub fn varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    pub fn field_varint(field: u32, v: u64, out: &mut Vec<u8>) {
        varint((field as u64) << 3, out);
        varint(v, out);
    }

    pub fn field_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
        varint(((field as u64) << 3) | 2, out);
        varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    pub fn field_str(field: u32, s: &str, out: &mut Vec<u8>) {
        field_bytes(field, s.as_bytes(), out);
    }

    pub fn value_info_tensor(name: &str, elem_type: u64, dims: &[Option<i64>]) -> Vec<u8> {
        let mut shape = Vec::new();
        for (idx, d) in dims.iter().enumerate() {
            let mut dim = Vec::new();
            match d {
                Some(v) => field_varint(1, *v as u64, &mut dim),
                None => field_str(2, &format!("d{idx}"), &mut dim),
            }
            field_bytes(1, &dim, &mut shape);
        }
        let mut tensor_type = Vec::new();
        field_varint(1, elem_type, &mut tensor_type);
        field_bytes(2, &shape, &mut tensor_type);

        let mut type_proto = Vec::new();
        field_bytes(1, &tensor_type, &mut type_proto);

        let mut vi = Vec::new();
        field_str(1, name, &mut vi);
        field_bytes(2, &type_proto, &mut vi);
        vi
    }

    pub fn float_tensor_proto(name: &str, dims: &[i64], values: &[f32]) -> Vec<u8> {
        let mut tp = Vec::new();
        for &d in dims {
            field_varint(1, d as u64, &mut tp);
        }
        field_varint(2, 1, &mut tp); // FLOAT = 1
        field_str(8, name, &mut tp);
        let mut raw = Vec::with_capacity(values.len() * 4);
        for &v in values {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        field_bytes(9, &raw, &mut tp);
        tp
    }

    pub fn identity_node(input: &str, output: &str, name: &str) -> Vec<u8> {
        let mut node = Vec::new();
        field_str(1, input, &mut node);
        field_str(2, output, &mut node);
        field_str(3, name, &mut node);
        field_str(4, "Identity", &mut node);
        node
    }

    pub fn build_gliner_test_onnx(num_spans: usize, num_labels: usize, logits: &[f32]) -> Vec<u8> {
        assert_eq!(logits.len(), num_spans * num_labels);
        let mut graph = Vec::new();
        field_bytes(
            1,
            &identity_node("const_logits", "logits", "emit_logits"),
            &mut graph,
        );
        field_str(2, "test_gliner_graph", &mut graph);
        field_bytes(
            5,
            &float_tensor_proto(
                "const_logits",
                &[1, num_spans as i64, num_labels as i64],
                logits,
            ),
            &mut graph,
        );
        // Standard GLiNER span ONNX inputs
        for vi in [
            value_info_tensor("input_ids", 7, &[Some(1), None]),
            value_info_tensor("attention_mask", 7, &[Some(1), None]),
            value_info_tensor("words_mask", 7, &[Some(1), None]),
            value_info_tensor("text_lengths", 7, &[Some(1), Some(1)]),
            value_info_tensor("span_idx", 7, &[Some(1), None, Some(2)]),
            value_info_tensor("span_mask", 9, &[Some(1), None]),
        ] {
            field_bytes(11, &vi, &mut graph);
        }
        field_bytes(
            12,
            &value_info_tensor(
                "logits",
                1,
                &[Some(1), Some(num_spans as i64), Some(num_labels as i64)],
            ),
            &mut graph,
        );

        let mut opset = Vec::new();
        field_varint(2, 13, &mut opset);

        let mut model = Vec::new();
        field_varint(1, 8, &mut model); // ir_version = 8
        field_bytes(7, &graph, &mut model);
        field_bytes(8, &opset, &mut model);
        model
    }

    pub fn build_classifier_test_onnx(logits: [f32; 2]) -> Vec<u8> {
        let mut graph = Vec::new();
        field_bytes(
            1,
            &identity_node("cls_logits", "logits", "emit_cls"),
            &mut graph,
        );
        field_str(2, "test_classifier_graph", &mut graph);
        field_bytes(
            5,
            &float_tensor_proto("cls_logits", &[1, 2], &logits),
            &mut graph,
        );
        for vi in [
            value_info_tensor("input_ids", 7, &[Some(1), None]),
            value_info_tensor("attention_mask", 7, &[Some(1), None]),
        ] {
            field_bytes(11, &vi, &mut graph);
        }
        field_bytes(
            12,
            &value_info_tensor("logits", 1, &[Some(1), Some(2)]),
            &mut graph,
        );

        let mut opset = Vec::new();
        field_varint(2, 13, &mut opset);

        let mut model = Vec::new();
        field_varint(1, 8, &mut model);
        field_bytes(7, &graph, &mut model);
        field_bytes(8, &opset, &mut model);
        model
    }
}

fn build_test_tokenizer_json() -> Vec<u8> {
    let vocab_words = [
        "[PAD]",
        "[UNK]",
        "[CLS]",
        "[SEP]",
        "<<ENT>>",
        "<<SEP>>",
        "person",
        "organization",
        "location",
        "project",
        "date",
        "time",
        "preference",
        "task",
        "event",
        "requires",
        "semantic",
        "interpretation",
        "direct",
        "source",
        "mentions",
        "only",
        "Alice",
        "met",
        "Bob",
        "in",
        "Paris",
        "MemStation",
        ".",
        "😀",
        "小",
        "林",
        "和",
    ];
    let mut vocab = serde_json::Map::new();
    for (idx, w) in vocab_words.iter().enumerate() {
        vocab.insert((*w).to_string(), serde_json::Value::from(idx as u64));
    }

    let json = serde_json::json!({
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": [
            {"id": 2, "content": "[CLS]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 3, "content": "[SEP]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 4, "content": "<<ENT>>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 5, "content": "<<SEP>>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true}
        ],
        "normalizer": null,
        "pre_tokenizer": {"type": "WhitespaceSplit"},
        "post_processor": {
            "type": "TemplateProcessing",
            "single": [
                {"SpecialToken": {"id": "[CLS]", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "[SEP]", "type_id": 0}}
            ],
            "pair": [
                {"SpecialToken": {"id": "[CLS]", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "[SEP]", "type_id": 0}},
                {"Sequence": {"id": "B", "type_id": 1}},
                {"SpecialToken": {"id": "[SEP]", "type_id": 0}}
            ],
            "special_tokens": {
                "[CLS]": {"id": "[CLS]", "ids": [2], "tokens": ["[CLS]"]},
                "[SEP]": {"id": "[SEP]", "ids": [3], "tokens": ["[SEP]"]}
            }
        },
        "decoder": null,
        "model": {
            "type": "WordLevel",
            "vocab": vocab,
            "unk_token": "[UNK]"
        }
    });
    serde_json::to_vec(&json).expect("serialize tokenizer json")
}

#[test]
fn test_word_splitters_char_and_whitespace_unicode_offsets() {
    let words = split_words("😀小林和小林", Splitter::Char);
    assert_eq!(words.len(), 6);
    assert_eq!(
        (
            words[4].char_start,
            words[4].char_end,
            words[4].text.as_str()
        ),
        (4, 5, "小")
    );
    assert_eq!(
        (
            words[5].char_start,
            words[5].char_end,
            words[5].text.as_str()
        ),
        (5, 6, "林")
    );

    let mixed = split_words("Alice met Bob in Paris.", Splitter::Whitespace);
    assert_eq!(
        mixed
            .iter()
            .map(|w| (w.text.as_str(), w.char_start, w.char_end))
            .collect::<Vec<_>>(),
        vec![
            ("Alice", 0, 5),
            ("met", 6, 9),
            ("Bob", 10, 13),
            ("in", 14, 16),
            ("Paris", 17, 22),
            (".", 22, 23),
        ]
    );

    assert!(split_words("   \t\n ", Splitter::Char).is_empty());
}

#[test]
fn test_encode_gliner_inputs_shapes_and_span_matrix() {
    let tok = tokenizers::Tokenizer::from_bytes(build_test_tokenizer_json()).unwrap();
    let words = split_words("Alice met Bob in Paris", Splitter::Whitespace);
    let encoded = encode_gliner_inputs(&words, &LABELS, &tok, 4, 512, "<<ENT>>", "<<SEP>>")
        .expect("encode gliner inputs");

    assert_eq!(encoded.effective_words, 5);
    assert_eq!(encoded.text_lengths[[0, 0]], 5);
    assert_eq!(encoded.span_idx.shape(), &[1, 20, 2]);
    assert_eq!(encoded.span_mask.shape(), &[1, 20]);

    // First word starts at 0, widths 0..4 are all valid (0..0, 0..1, 0..2, 0..3).
    assert!(encoded.span_mask[[0, 0]]);
    assert_eq!(encoded.span_idx[[0, 3, 0]], 0);
    assert_eq!(encoded.span_idx[[0, 3, 1]], 3);
    // Last word (idx 4): only width 0 is valid; widths 1..4 are masked false.
    assert!(encoded.span_mask[[0, 4 * 4]]);
    assert!(!encoded.span_mask[[0, 4 * 4 + 1]]);
    assert!(!encoded.span_mask[[0, 4 * 4 + 3]]);

    // words_mask has exact 1-based word indices 1..=5 on text tokens.
    let nonzero_words: Vec<i64> = encoded
        .words_mask
        .iter()
        .copied()
        .filter(|&w| w > 0)
        .collect();
    assert_eq!(nonzero_words, vec![1, 2, 3, 4, 5]);
}

#[test]
fn test_decode_span_and_action_logits_4d_and_3d() {
    let text = "Alice met Bob in Paris.";
    let words = split_words(text, Splitter::Whitespace); // 6 tokens incl "."
    let max_width = 3;

    // 4D logits [1, 6, 3, 9]: Alice (0, width 0) -> person (idx 0), "Paris." (4, width 1) -> location (idx 2)
    let mut logits4 = Array4::<f32>::from_elem((1, words.len(), max_width, LABELS.len()), -10.0);
    logits4[[0, 0, 0, 0]] = 3.0; // Alice -> person (~0.9526)
    logits4[[0, 4, 1, 2]] = 2.5; // "Paris." -> location, trimmed to "Paris" by normalize_spans!
    // Overlapping lower-confidence span on "Alice met" (0, width 1) -> suppressed by flat_ner
    logits4[[0, 0, 1, 1]] = 1.0;

    let spans = decode_span_logits(
        text,
        &words,
        &LABELS,
        logits4.view().into_dyn(),
        max_width,
        0.5,
        true,
    )
    .expect("decode 4D span logits");
    assert_eq!(spans.len(), 2);
    assert_eq!(
        (
            spans[0].start,
            spans[0].end,
            spans[0].text.as_str(),
            spans[0].label.as_str()
        ),
        (0, 5, "Alice", "person")
    );
    assert_eq!(
        (
            spans[1].start,
            spans[1].end,
            spans[1].text.as_str(),
            spans[1].label.as_str()
        ),
        (17, 22, "Paris", "location")
    );

    // Action logits 3D [1, W*K, 2]
    let mut act3 = Array3::<f32>::from_elem((1, words.len() * max_width, 2), -5.0);
    act3[[0, 0, 0]] = 2.0; // requires semantic interpretation
    act3[[0, 0, 1]] = 0.0; // direct source mentions only
    let score = decode_action_logits(act3.view().into_dyn(), words.len(), max_width)
        .expect("decode 3D action logits");
    let expected = 1.0 / (1.0 + (-2.0_f64).exp());
    assert!((score - expected).abs() < 1e-6);
}

#[test]
fn test_gliner_onnx_runtime_in_memory_and_local_dir_end_to_end() {
    let text = "Alice met Bob in Paris";
    let words = split_words(text, Splitter::Char);
    assert_eq!(words.len(), 5);
    let max_width = 4;
    let num_spans = words.len() * max_width;

    // Build real ONNX logits tensor [1, 20, 9] activating:
    // - word 0 ("Alice", width 0) as person (label 0) -> logit 4.0
    // - word 2 ("Bob", width 0) as person (label 0) -> logit 3.0
    // - word 4 ("Paris", width 0) as location (label 2) -> logit 3.5
    let mut logits = vec![-8.0_f32; num_spans * LABELS.len()];
    let set_logit = |buf: &mut [f32], word: usize, width: usize, label_idx: usize, val: f32| {
        buf[(word * max_width + width) * LABELS.len() + label_idx] = val;
    };
    set_logit(&mut logits, 0, 0, 0, 4.0);
    set_logit(&mut logits, 2, 0, 0, 3.0);
    set_logit(&mut logits, 4, 0, 2, 3.5);

    let gliner_onnx = onnx_pb::build_gliner_test_onnx(num_spans, LABELS.len(), &logits);
    // Dedicated classifier ONNX outputting [2.0, 0.0] -> softmax[0] = sigmoid(2.0) ≈ 0.8808
    let cls_onnx = onnx_pb::build_classifier_test_onnx([2.0, 0.0]);
    let tok_bytes = build_test_tokenizer_json();

    let mut cfg = GlinerConfig::from_local_dir(
        "test/gliner-onnx",
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee3",
        Splitter::Char,
        "/tmp/unused-in-memory",
    );
    cfg.max_width = max_width;
    cfg.threshold = 0.5;

    let extractor =
        GlinerOnnxExtractor::from_in_memory(cfg.clone(), &gliner_onnx, &tok_bytes, Some(&cls_onnx))
            .expect("initialize real ort::Session from in-memory ONNX");

    // Source extraction runs BOTH span ONNX session and classifier ONNX session.
    let src_obs = extractor
        .extract(text, ExtractionPurpose::Source)
        .expect("real ONNX source extraction");
    assert!(src_obs.supported);
    let expected_sem = 1.0 / (1.0 + (-2.0_f64).exp());
    assert!((src_obs.needs_semantic - expected_sem).abs() < 1e-5);
    assert_eq!(
        src_obs
            .spans
            .iter()
            .map(|s| (s.start, s.end, s.text.as_str(), s.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, 5, "Alice", "person"),
            (10, 13, "Bob", "person"),
            (17, 22, "Paris", "location"),
        ]
    );

    // Query extraction skips classifier ONNX session and emits needs_semantic == 0.0.
    let qry_obs = extractor
        .extract(text, ExtractionPurpose::Query)
        .expect("real ONNX query extraction");
    assert_eq!(qry_obs.needs_semantic, 0.0);
    assert_eq!(qry_obs.spans, src_obs.spans);

    // Test filesystem loader `GlinerOnnxExtractor::load` with `gliner_config.json`, `model.onnx`,
    // `classifier.onnx`, and `tokenizer.json`.
    let temp_dir =
        std::env::temp_dir().join(format!("memstation-extractor-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();
    std::fs::write(temp_dir.join("model.onnx"), &gliner_onnx).unwrap();
    std::fs::write(temp_dir.join("classifier.onnx"), &cls_onnx).unwrap();
    std::fs::write(temp_dir.join("tokenizer.json"), &tok_bytes).unwrap();
    std::fs::write(
        temp_dir.join("gliner_config.json"),
        format!(r#"{{"max_width":{max_width},"max_len":256,"ent_token":"<<ENT>>","sep_token":"<<SEP>>"}}"#),
    )
    .unwrap();

    let disk_cfg = GlinerConfig::from_local_dir(
        "test/gliner-disk",
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee3",
        Splitter::Char,
        &temp_dir,
    );
    let disk_extractor = GlinerOnnxExtractor::load(disk_cfg).expect("load local ONNX model dir");
    let disk_obs = disk_extractor
        .extract(text, ExtractionPurpose::Source)
        .expect("disk ONNX extraction");
    assert_eq!(disk_obs.spans, src_obs.spans);
    assert!((disk_obs.needs_semantic - expected_sem).abs() < 1e-5);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_gliner_hf_loader_rejects_mutable_revisions() {
    for bad_rev in [
        "main",
        "latest",
        "pinned",
        "CF5593A5D45E3BBF204B9DF621B13B1C0CF25EE3",
    ] {
        let cfg = GlinerConfig::from_hf("fastino/gliner2.5-multi-v1", bad_rev, Splitter::Char);
        let err = match GlinerOnnxExtractor::load(cfg) {
            Ok(_) => panic!("expected mutable revision {bad_rev:?} to be rejected"),
            Err(err) => err,
        };
        assert!(
            matches!(err, ExtractorError::InvalidRevision(_)),
            "expected InvalidRevision for {bad_rev:?}, got {err:?}"
        );
    }
}

#[test]
fn test_gliner_config_validation_and_truncation_and_non_finite_logits() {
    let mut bad_thresh = GlinerConfig::from_hf(
        "fastino/gliner2.5-multi-v1",
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee3",
        Splitter::Char,
    );
    bad_thresh.threshold = 0.0;
    assert!(bad_thresh.validate().is_err());

    let mut bad_width = GlinerConfig::from_hf(
        "fastino/gliner2.5-multi-v1",
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee3",
        Splitter::Char,
    );
    bad_width.max_width = 0;
    assert!(bad_width.validate().is_err());

    // Truncation at small max_length keeps [SEP] and strictly contiguous 1..=effective_words.
    let tok = tokenizers::Tokenizer::from_bytes(build_test_tokenizer_json()).unwrap();
    let words = split_words("Alice met Bob in Paris", Splitter::Whitespace);
    // Prompt for 9 labels: [CLS](1) + 9*(<<ENT>> + label)(18) + <<SEP>>(1) = 20 tokens + [SEP](1) = 21.
    // With max_length = 23, only 2 words ("Alice", "met") fit!
    let truncated = encode_gliner_inputs(&words, &LABELS, &tok, 4, 23, "<<ENT>>", "<<SEP>>")
        .expect("truncate gliner inputs");
    assert_eq!(truncated.effective_words, 2);
    assert_eq!(truncated.words.len(), 2);
    assert_eq!(truncated.input_ids.shape()[1], 23);
    assert_eq!(truncated.input_ids[[0, 22]], 3); // closing [SEP] preserved
    let nonzero: Vec<i64> = truncated
        .words_mask
        .iter()
        .copied()
        .filter(|&v| v > 0)
        .collect();
    assert_eq!(nonzero, vec![1, 2]);

    // Non-finite logits rejected cleanly
    let mut nan_spans = Array4::<f32>::from_elem((1, 2, 2, LABELS.len()), -5.0);
    nan_spans[[0, 0, 0, 0]] = f32::NAN;
    assert!(
        decode_span_logits(
            "Alice met",
            &words[..2],
            &LABELS,
            nan_spans.view().into_dyn(),
            2,
            0.5,
            true
        )
        .is_err()
    );

    let mut inf_act = Array3::<f32>::from_elem((1, 4, 2), 0.0);
    inf_act[[0, 0, 1]] = f32::INFINITY;
    assert!(decode_action_logits(inf_act.view().into_dyn(), 2, 2).is_err());
}

#[test]
fn test_gliner_onnx_whitespace_only_text_returns_empty_observation() {
    let gliner_onnx =
        onnx_pb::build_gliner_test_onnx(4, LABELS.len(), &vec![-5.0; 4 * LABELS.len()]);
    let tok_bytes = build_test_tokenizer_json();
    let cfg = GlinerConfig::from_local_dir(
        "test/gliner-ws",
        "cf5593a5d45e3bbf204b9df621b13b1c0cf25ee3",
        Splitter::Char,
        "/tmp/unused",
    );
    let extractor = GlinerOnnxExtractor::from_in_memory(cfg, &gliner_onnx, &tok_bytes, None)
        .expect("build extractor");
    let obs = extractor
        .extract("   \t\n  ", ExtractionPurpose::Source)
        .expect("whitespace-only returns empty observation");
    assert!(obs.spans.is_empty());
    assert_eq!(obs.needs_semantic, 0.0);
    assert!(obs.supported);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_wrong_methods_chunked_overflow_and_in_process_busy() {
    let (addr, _gate, handle) =
        spawn_test_server(default_mock(), HttpConfig::new("token").unwrap()).await;

    // Wrong methods return 404 JSON (not bare 405) with Cache-Control: no-store
    let get_extract = send_raw_http(addr, "GET", "/extract", &[], &[]).await;
    assert_eq!(get_extract.status, 404);
    assert_eq!(
        get_extract.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let post_health = send_raw_http(addr, "POST", "/health/ready", &[], &[]).await;
    assert_eq!(post_health.status, 404);

    // Chunked transfer encoding > MAX_BODY is rejected with 400
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let chunk_size = MAX_BODY + 1;
    let headers = "POST /extract HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nAuthorization: Bearer token\r\nTransfer-Encoding: chunked\r\n\r\n";
    let _ = stream.write_all(headers.as_bytes()).await;
    let _ = stream
        .write_all(format!("{chunk_size:x}\r\n").as_bytes())
        .await;
    let _ = stream.write_all(&vec![b'a'; chunk_size]).await;
    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
    let _ = stream.flush().await;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") && raw.ends_with(b"}") {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => break,
            Err(e) => panic!("chunked read failed: {e:?}"),
        }
    }
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.starts_with("HTTP/1.1 400"),
        "unexpected response: {text}"
    );

    handle.abort();

    // InProcessExtractor returns ExtractorError::Busy when gate is occupied & timeout expires.
    let in_proc = InProcessExtractor::new(
        default_mock(),
        Duration::from_millis(10),
        Duration::from_millis(10),
        1,
    );
    assert!(in_proc.gate().acquire(Duration::ZERO, false));
    let err = in_proc
        .extract_async("hello", ExtractionPurpose::Query)
        .await
        .unwrap_err();
    assert!(matches!(err, ExtractorError::Busy));
    in_proc.gate().release();
}
