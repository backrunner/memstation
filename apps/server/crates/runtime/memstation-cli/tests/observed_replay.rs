//! Opt-in process contract. Requires a new local database and isolated Redis.
//! No deployed accounts, model keys or external requests are used.
use std::{
    env, fs,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{Json, Router, extract::State, routing::post};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};
use uuid::Uuid;

#[derive(Default)]
struct Mock {
    planners: AtomicUsize,
    readers: AtomicUsize,
    judges: AtomicUsize,
    vectors: AtomicUsize,
    leaks: AtomicUsize,
}

async fn chat(State(mock): State<Arc<Mock>>, Json(body): Json<Value>) -> Json<Value> {
    let model = body["model"].as_str().unwrap_or_default();
    let payload = body["messages"].to_string();
    if payload.contains("private-turn-")
        || payload.contains("private-question")
        || payload.contains("synthetic-sample")
        || (model != "judge" && payload.contains("09:00"))
    {
        mock.leaks.fetch_add(1, Ordering::Relaxed);
    }
    let text = match model {
        "planner" => {
            if mock.planners.fetch_add(1, Ordering::Relaxed) == 0 {
                json!({"queries":[null]})
            } else {
                json!({"queries":["工作坊","行程"]})
            }.to_string()
        }
        "reader" => {
            mock.readers.fetch_add(1, Ordering::Relaxed);
            "observed".to_owned()
        }
        "judge" => {
            mock.judges.fetch_add(1, Ordering::Relaxed);
            json!({"correct":false,"reason":"test response"}).to_string()
        }
        "summary" => json!({"summary":"工作坊","topic_label":"workshop","keywords":["工作坊"],"importance":1.0,"decay_factor":1.0}).to_string(),
        "analysis" => json!({
            "items": [{
                "key":"workshop", "type":"entity", "title":"工作坊",
                "status":"active", "entity_kind":"place", "canonical_name":"工作坊",
                "content":"工作坊", "importance":1.0, "decay_factor":1.0, "confidence":1.0,
                "quotes":[{"source_id":"msg-1", "text":"工作坊"}]
            }]
        }).to_string(),
        _ => panic!("unexpected generation model"),
    };
    Json(
        json!({"id":"response","object":"chat.completion","created":1,"model":model,
        "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}}),
    )
}

async fn embed(State(mock): State<Arc<Mock>>, Json(body): Json<Value>) -> Json<Value> {
    let count = body["input"].as_array().map_or(1, Vec::len);
    mock.vectors.fetch_add(count, Ordering::Relaxed);
    let data = (0..count)
        .map(|index| json!({"index":index,"object":"embedding","embedding":[0.6,0.8,0.0,0.0]}))
        .collect::<Vec<_>>();
    Json(
        json!({"object":"list","model":"vector","data":data,"usage":{"prompt_tokens":count,"total_tokens":count}}),
    )
}

async fn ready(base: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()?;
    for _ in 0..100 {
        if client
            .get(format!("{base}/health/ready"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("isolated server never became ready")
}

fn fixture(path: &Path) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/observed_history.json"
    ))?;
    let turns = data["samples"][0]["sessions"][0]["turns"]
        .as_array_mut()
        .unwrap();
    for n in 0..98 {
        turns.push(json!({"id":format!("unused-{n}"),"role":"user","speaker":"阿澄","text":format!("工作坊行程备忘 {n}")}));
    }
    data["samples"][0]["sessions"][1]["turns"][0]["text"] = json!("这次去工作坊我会走北门。");
    fs::write(path, serde_json::to_vec(&data)?)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a fresh memstation_eval_* PostgreSQL database and private Redis"]
async fn observed_history_survives_real_worker_and_resume() -> Result<()> {
    let pg = env::var("MEMSTATION_TEST_DATABASE_URL")?;
    let redis = env::var("MEMSTATION_TEST_REDIS_URL")?;
    let root = std::path::PathBuf::from(env::var("MEMSTATION_TEST_OBSERVED_OUT")?);
    ensure!(
        root.is_absolute() && !root.exists(),
        "a new private output directory is required"
    );
    let parsed = reqwest::Url::parse(&pg)?;
    ensure!(
        matches!(parsed.scheme(), "postgres" | "postgresql")
            && parsed.path().starts_with("/memstation_eval_")
            && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]") | None)
            && parsed.query_pairs().all(|(k, v)| match k.as_ref() {
                "host" => v.starts_with('/'),
                "port" | "sslmode" => true,
                _ => false,
            })
    );
    let r = reqwest::Url::parse(&redis)?;
    ensure!(
        (r.scheme() == "redis+unix" && r.host_str().is_none())
            || (r.scheme() == "redis" && matches!(r.host_str(), Some("127.0.0.1" | "[::1]")))
    );
    let pool = PgPool::connect(&pg).await?;
    let fresh:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_tables WHERE schemaname='public') AND current_database() LIKE 'memstation_eval_%'").fetch_one(&pool).await?;
    ensure!(fresh, "requires an unused evaluation database");
    fs::create_dir(&root)?;
    let mock = Arc::new(Mock::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let upstream = format!("http://{}/v1", listener.local_addr()?);
    let router = Router::new()
        .route("/v1/embeddings", post(embed))
        .route("/v1/chat/completions", post(chat))
        .with_state(mock.clone());
    let stub = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let port = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .port()
        .to_string();
    let base = format!("http://127.0.0.1:{port}");
    let token = Uuid::new_v4().to_string();
    let master = Uuid::new_v4().to_string();
    let fixture_path = root.join("transcript.json");
    fixture(&fixture_path)?;
    let out = root.join("replay");
    let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../migrations");
    let command = |arg: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_memstation"));
        cmd.arg(arg)
            .env_clear()
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .env("HOME", &root)
            .env("DATABASE_URL", &pg)
            .env("REDIS_URL", &redis)
            .env("MEMSTATION_PORT", &port)
            .env("MEMSTATION_GRPC_PORT", "0")
            .env("MEMSTATION_HOST", "127.0.0.1")
            .env("MEMSTATION_ADMIN_TOKEN", &token)
            .env("MEMSTATION_MASTER_KEY", &master)
            .env("MEMSTATION_EVAL_USER_ID", "admin")
            .env("MEMSTATION_EVAL_BASE_URL", &base)
            .env("VECTOR_STORE_BACKEND", "pgvector")
            .env("MEMSTATION_INGESTION_WINDOW_BUDGET", "65536")
            .env("MEMSTATION_MEMORY_PROCESSING_STRATEGY", "generative")
            .env("MEMSTATION_RERANK_MIN_CANDIDATES", "20")
            .env("MEMSTATION_RERANK_MAX_CANDIDATES", "50")
            .env("OPENAI_API_KEY", "local")
            .env("OPENAI_BASE_URL", &upstream)
            .env("SUMMARY_MODEL", "summary")
            .env("ANALYSIS_MODEL", "analysis")
            .env("CHAT_MODEL", "reader")
            .env("MEMSTATION_EMBEDDING_DIMENSIONS", "4")
            .env("MEMSTATION_LOG_LEVEL", "warn");
        for (role, model) in [
            ("PLANNER", "planner"),
            ("ANSWERER", "reader"),
            ("JUDGE", "judge"),
            ("EMBEDDING", "vector"),
        ] {
            cmd.env(format!("{role}_API_KEY"), "local")
                .env(format!("{role}_MODEL"), model)
                .env(format!("{role}_BASE_URL"), &upstream);
        }
        cmd
    };
    let pipeline = |dataset: &Path, destination: &Path| {
        let mut cmd = command("eval");
        cmd.args([
            "locomo-pipeline",
            "--dataset-format",
            "daily_chat",
            "--prefix",
            "eval-replay",
            "--code-revision",
            "process-contract",
            "--embedding-revision",
            "vector-v1",
            "--modes",
            "raw,derived,combined",
            "--context-format",
            "evidence",
            "--source-neighbor-turns",
            "1",
            "--dataset",
        ])
        .arg(dataset)
        .arg("--out")
        .arg(destination);
        cmd
    };
    // Reject invalid annotations even before the database or service is available.
    let mut broken: Value = serde_json::from_slice(&fs::read(&fixture_path)?)?;
    broken["samples"][0]["questions"][0]["evidence"] = json!(["private-turn-a", "private-turn-a"]);
    let invalid = root.join("duplicate.json");
    let empty = root.join("invalid");
    fs::write(&invalid, serde_json::to_vec(&broken)?)?;
    let rejected = timeout(Duration::from_secs(10), pipeline(&invalid, &empty).output()).await??;
    ensure!(!rejected.status.success());
    ensure!(
        String::from_utf8_lossy(&rejected.stderr).contains("duplicate or unknown evidence turn"),
        "expected a local reference error"
    );
    assert!(!empty.exists());
    assert_eq!(mock.vectors.load(Ordering::Relaxed), 0);
    assert_eq!(mock.readers.load(Ordering::Relaxed), 0);
    ensure!(
        command("migrate")
            .arg("--migrations-dir")
            .arg(migrations)
            .status()
            .await?
            .success(),
        "migration failed"
    );
    ensure!(command("seed").status().await?.success(), "seed failed");
    let mut server = command("serve").spawn()?;
    let mut worker = command("worker")
        .args(["--poll-interval-ms", "15"])
        .spawn()?;
    let mut relay = command("scheduler")
        .args(["--relay-interval-ms", "30"])
        .spawn()?;
    ready(&base).await?;
    let run = || async {
        let mut cmd = pipeline(&fixture_path, &out);
        timeout(Duration::from_secs(75), cmd.status())
            .await
            .context("observation timeout")?
            .map(|s| s.success())
            .map_err(anyhow::Error::from)
    };
    for i in 0..2 {
        ensure!(run().await?, "pipeline attempt {i} failed");
        let report: Value = serde_json::from_slice(&fs::read(out.join("pipeline.json"))?)?;
        assert_eq!(report["completed_sessions"], 2);
        let stages = report["stages"].as_array().unwrap();
        assert_eq!(stages[0]["receipt_ids"].as_array().unwrap().len(), 2);
        assert!(stages[0]["window_ids"].as_array().unwrap().len() >= 2);
        assert_eq!(stages[0]["generation_id"], stages[1]["generation_id"]);
        assert!(
            stages[0]["processing_policy_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert_eq!(
            stages[0]["processing_policy_id"],
            report["manifest"]["observed_history"]["processing_policy"]["identity"]
        );
        assert_eq!(
            report["manifest"]["observed_history"]["runtime"]["rerank_max_candidates"],
            50
        );
        fs::copy(
            out.join("pipeline.json"),
            root.join(format!("verified-{i}.json")),
        )?;
        // All windows mention the same name. Editing one must leave the
        // others independently addressable, with their own quote evidence.
        let windows: Vec<_> = stages
            .iter()
            .flat_map(|s| s["window_ids"].as_array().unwrap())
            .map(|id| id.as_str().unwrap().to_owned())
            .collect();
        let observations: (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*),count(DISTINCT mi.conversation_id),count(DISTINCT mi.node_id)
             FROM memory_items mi JOIN memory_nodes n ON n.id=mi.node_id
             WHERE mi.item_type='entity' AND mi.metadata->>'canonical_name'='工作坊'
               AND mi.conversation_id = ANY($1) AND mi.deleted_at IS NULL
               AND n.embedding_status='ready'",
        )
        .bind(&windows)
        .fetch_one(&pool)
        .await?;
        let expected = windows.len() as i64;
        assert_eq!(observations, (expected, expected, expected));
        let answers = report["answers"].as_array().unwrap();
        assert_eq!(answers.len(), 3);
        assert_eq!(report["manifest"]["processing"]["semantic_episodes"], false);
        assert_eq!(report["manifest"]["embedding"]["model"], "vector");
        assert_eq!(answers[0]["citation_recall"], 1.0);
        assert_eq!(answers[1]["citation_recall"], 1.0);
        assert!(answers.iter().all(|a| a["rerank"]["status"] == "disabled"));
        assert_eq!(answers[0]["source_refs"].as_array().unwrap().len(), 102);
        // The first quote plus its immediate neighbor, then one message
        // in each of the two single-message windows. Never all 102.
        assert_eq!(answers[1]["source_refs"].as_array().unwrap().len(), 4);
        assert!(
            answers[1]["context"]
                .as_str()
                .unwrap()
                .contains("工作坊九点开门")
        );
        assert_eq!(answers[2]["source_refs"].as_array().unwrap().len(), 102);
        assert!(
            answers
                .iter()
                .all(|a| a["judged"] == true && a["correct"] == false)
        );
        assert_eq!(mock.readers.load(Ordering::Relaxed), 3);
        assert_eq!(mock.judges.load(Ordering::Relaxed), 3);
        assert_eq!(mock.leaks.load(Ordering::Relaxed), 0);
        assert!(mock.vectors.load(Ordering::Relaxed) > 0);
    }
    // Changing a score without touching the reader context cannot create
    // a successful run. Missing files must not trigger a second provider call.
    let vectors = mock.vectors.load(Ordering::Relaxed);
    let report: Value = serde_json::from_slice(&fs::read(out.join("pipeline.json"))?)?;
    let question = report["answers"][0]["question_id"].as_str().unwrap();
    let answer_file = out.join("answers").join(format!("{question}-raw.json"));
    let saved = root.join("intact-answer.json");
    fs::rename(&answer_file, &saved)?;
    let mut altered: Value = serde_json::from_slice(&fs::read(&saved)?)?;
    altered["correct"] = json!(true);
    fs::write(&answer_file, serde_json::to_vec(&altered)?)?;
    ensure!(!run().await?, "altered score accepted");
    let rejected: Value = serde_json::from_slice(&fs::read(out.join("pipeline.json"))?)?;
    assert_eq!(rejected["answers"][0]["judged"], false);
    assert_eq!(rejected["answers"][0]["correct"], false);
    assert_eq!(rejected["answers"][1]["judged"], true);
    fs::rename(&answer_file, root.join("altered-answer.json"))?;
    ensure!(!run().await?, "missing completed answer was recomputed");
    assert!(!answer_file.exists());
    fs::rename(&saved, &answer_file)?;

    let missing = out.join("sources/sample-00000/session-00001.json");
    fs::rename(&missing, root.join("missing-session.json"))?;
    ensure!(
        !run().await?,
        "missing ingestion checkpoint was regenerated"
    );
    assert!(!missing.exists());
    fs::rename(root.join("missing-session.json"), &missing)?;
    assert_eq!(mock.vectors.load(Ordering::Relaxed), vectors);

    // A stale successful checkpoint must neither count as correct nor trigger a retry.
    let stage_file = out.join("sources/sample-00000/session-00000.json");
    let mut stage: Value = serde_json::from_slice(&fs::read(&stage_file)?)?;
    fs::copy(&stage_file, root.join("intact-session.json"))?;
    stage["verified_sha256"] = json!("invalid");
    fs::write(stage_file, serde_json::to_vec(&stage)?)?;
    ensure!(!run().await?, "stale source fingerprint accepted");
    let report: Value = serde_json::from_slice(&fs::read(out.join("pipeline.json"))?)?;
    assert_eq!(report["completed_sessions"], 0);
    assert!(
        report["answers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["judged"] == false && a["error"].as_str().is_some_and(|s| !s.is_empty()))
    );
    assert_eq!(mock.readers.load(Ordering::Relaxed), 3);
    assert_eq!(mock.judges.load(Ordering::Relaxed), 3);
    let stats:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM source_messages), count(*),count(*) FILTER (WHERE revoked_at IS NOT NULL) FROM api_keys WHERE name='Observed history replay'").fetch_one(&pool).await?;
    assert_eq!(stats, (102, 5, 5));

    let alternate = |name: &str, mode: &str, option: &str| {
        let mut cmd = command("eval");
        cmd.args([
            "locomo-pipeline",
            "--dataset-format",
            "daily_chat",
            "--prefix",
            "eval-replay",
            "--code-revision",
            "process-contract",
            "--embedding-revision",
            "vector-v1",
            "--modes",
            mode,
            option,
            "--dataset",
        ])
        .arg(&fixture_path)
        .arg("--out")
        .arg(root.join(name));
        cmd
    };
    for (name, mode, option) in [
        ("unsupported", "gateway", "--refine-evidence=false"),
        ("empty-budget", "raw", "--answer-output-tokens=0"),
        ("overspend", "raw", "--answer-output-tokens=1000001"),
        ("large-pool", "raw", "--top-n=101"),
        ("wrong-policy", "raw", "--semantic-episodes=true"),
    ] {
        ensure!(!alternate(name, mode, option).status().await?.success());
        assert!(!root.join(name).join("pipeline.json").exists());
    }
    // A malformed successful planner reply is a charged error. It cannot
    // fall through to the reader or be retried after resumption.
    for _ in 0..2 {
        ensure!(
            !timeout(
                Duration::from_secs(75),
                alternate("planner", "raw", "--refine-evidence").status()
            )
            .await??
            .success()
        );
        let failed: Value = serde_json::from_slice(&fs::read(root.join("planner/pipeline.json"))?)?;
        let a = &failed["answers"][0];
        assert_eq!(failed["completed_sessions"], 2);
        assert_eq!(failed["modes"]["raw"]["errors"], 1);
        assert_eq!(a["judged"], false);
        assert_eq!(a["planner_attempts"], 1);
        assert_eq!(a["planner_usage"]["total_tokens"], 10);
        assert_eq!(mock.planners.load(Ordering::Relaxed), 1);
        assert_eq!(mock.readers.load(Ordering::Relaxed), 3);
        assert_eq!(mock.judges.load(Ordering::Relaxed), 3);
        assert_eq!(mock.leaks.load(Ordering::Relaxed), 0);
    }
    // A valid plan must use both follow-ups in the original raw-only scope.
    // On resume all calls, the stored trace and reported usage stay frozen.
    let mut first = None;
    for _ in 0..2 {
        let status = timeout(
            Duration::from_secs(75),
            alternate("planned", "raw", "--refine-evidence").status(),
        )
        .await??;
        ensure!(status.success());
        let planned: Value =
            serde_json::from_slice(&fs::read(root.join("planned/pipeline.json"))?)?;
        let answer = &planned["answers"][0];
        assert_eq!(answer["judged"], true);
        assert_eq!(answer["planner_attempts"], 1);
        assert_eq!(answer["planner_model_returned"], "planner");
        assert_eq!(answer["planner_usage"]["total_tokens"], 10);
        let followups = answer["followup_retrievals"].as_array().unwrap();
        assert_eq!(followups.len(), 2);
        for turn in followups {
            let docs = turn["memories"].as_array().unwrap();
            assert!(!docs.is_empty());
            assert!(docs.iter().all(|doc| doc["type"] == "segment"
                && doc["workspace_id"] == planned["stages"][0]["workspace_id"]
                && doc["generation_id"] == planned["stages"][0]["generation_id"]));
        }
        assert_eq!(answer["source_refs"].as_array().unwrap().len(), 102);
        assert_eq!(mock.planners.load(Ordering::Relaxed), 2);
        assert_eq!(mock.readers.load(Ordering::Relaxed), 4);
        assert_eq!(mock.judges.load(Ordering::Relaxed), 4);
        assert_eq!(mock.leaks.load(Ordering::Relaxed), 0);
        let trace = (answer.clone(), mock.vectors.load(Ordering::Relaxed));
        if let Some(saved) = first.as_ref() {
            assert_eq!(saved, &trace);
        } else {
            first = Some(trace);
        }
    }
    // Plain derived records and their provenance metadata alone do not
    // make any raw source visible to the reader.
    let unexpanded = timeout(
        Duration::from_secs(75),
        alternate("unexpanded", "derived", "--context-format=plain").status(),
    )
    .await??;
    ensure!(unexpanded.success());
    let plain: Value = serde_json::from_slice(&fs::read(root.join("unexpanded/pipeline.json"))?)?;
    assert_eq!(plain["answers"][0]["citation_recall"], 0.0);
    assert!(plain["answers"][0].get("source_refs").is_none());
    assert_eq!(mock.planners.load(Ordering::Relaxed), 2);
    assert_eq!(mock.readers.load(Ordering::Relaxed), 5);
    assert_eq!(mock.judges.load(Ordering::Relaxed), 5);
    assert_eq!(mock.leaks.load(Ordering::Relaxed), 0);
    let all:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM source_messages), count(*),count(*) FILTER (WHERE revoked_at IS NOT NULL) FROM api_keys WHERE name='Observed history replay'").fetch_one(&pool).await?;
    assert_eq!(all, (408, 10, 10));
    server.kill().await?;
    relay.kill().await?;
    worker.kill().await?;
    stub.abort();
    Ok(())
}
