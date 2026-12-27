//! Pure-Rust evaluation command dispatch, paired LongMemEval guards, and two-group integration checks.

mod longmemeval_guard;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::eval_runner::{
    EvalLiveReplayArgs, EvalLocomoGuardArgs, EvalLocomoPipelineArgs, EvalQaEvalArgs,
    EvalRecoveryArgs, EvalRunArgs, EvalStoreLoadArgs, run_eval_benchmark, run_live_replay,
    run_locomo_guard, run_locomo_pipeline, run_qa_eval, run_recovery_drill, run_store_load,
};

#[derive(Debug, Clone, Subcommand)]
pub enum EvalCommand {
    /// Run deterministic or provider-backed memory retrieval benchmarks (repo-native, LOCOMO, LongMemEval).
    Run(EvalRunArgs),
    /// Run worker backlog & crash-recovery drill verifying zero lost jobs within drain budget.
    Recovery(EvalRecoveryArgs),
    /// Run live store/search load test against a dedicated loopback MemStation HTTP server.
    StoreLoad(EvalStoreLoadArgs),
    /// Replay source conversations against a live loopback server and measure recall & isolation.
    LiveReplay(EvalLiveReplayArgs),
    /// Judge LongMemEval QA hypotheses with an OpenAI-compatible judge keeping failures in denominator.
    QaEval(EvalQaEvalArgs),
    /// Guard candidate LOCOMO reports against baseline regressions and denominator/protocol drift.
    LocomoGuard(EvalLocomoGuardArgs),
    /// Estimate the best possible paired improvement from changed inputs, offline.
    LongmemevalPreflight(longmemeval_guard::PlanArgs),
    /// Check paired LongMemEval answers and visible evidence against two frozen controls.
    LongmemevalGuard(longmemeval_guard::GuardArgs),
    /// Run end-to-end LOCOMO or daily-chat ingestion, retrieval, answering, judging, or rescoring.
    LocomoPipeline(Box<EvalLocomoPipelineArgs>),
}

#[derive(Debug, Clone, Subcommand)]
pub enum IntegrationCommand {
    /// Exercise two preconfigured disposable workspaces via independent ingestion & scoped recall.
    TwoGroups(TwoGroupsArgs),
}

#[derive(Debug, Clone, Args)]
pub struct TwoGroupsArgs {
    /// Print the dry-run verification plan JSON without making HTTP calls.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
}

pub async fn run_eval(cmd: EvalCommand) -> Result<()> {
    match cmd {
        EvalCommand::Run(args) => {
            let _ = run_eval_benchmark(&args).await?;
            Ok(())
        }
        EvalCommand::Recovery(args) => {
            let _ = run_recovery_drill(&args).await?;
            Ok(())
        }
        EvalCommand::StoreLoad(args) => {
            let _ = run_store_load(&args).await?;
            Ok(())
        }
        EvalCommand::LiveReplay(args) => {
            let _ = run_live_replay(&args).await?;
            Ok(())
        }
        EvalCommand::QaEval(args) => {
            let _ = run_qa_eval(&args).await?;
            Ok(())
        }
        EvalCommand::LocomoGuard(args) => {
            let _ = run_locomo_guard(&args)?;
            Ok(())
        }
        EvalCommand::LongmemevalPreflight(args) => longmemeval_guard::inspect(&args),
        EvalCommand::LongmemevalGuard(args) => longmemeval_guard::run(&args),
        EvalCommand::LocomoPipeline(args) => {
            let _ = run_locomo_pipeline(&args).await?;
            Ok(())
        }
    }
}

pub async fn run_integration(cmd: IntegrationCommand) -> Result<()> {
    match cmd {
        IntegrationCommand::TwoGroups(args) => run_two_groups(args.dry_run).await,
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn str_field<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

fn bool_field(obj: &Value, key: &str) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn has_truthy_field(obj: &Value, key: &str) -> bool {
    match obj.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
    }
}

pub(super) fn write_private_json(path: &Path, value: &Value, exclusive: bool) -> Result<()> {
    let mut rendered = serde_json::to_string_pretty(value)?;
    rendered.push('\n');
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if exclusive {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    file.write_all(rendered.as_bytes())?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

struct GroupSpec {
    workspace: String,
    key: String,
    integration: String,
    space: String,
    receipt_id: String,
    message_id: String,
}

fn require_env(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("missing required environment variable {name}"))
}

async fn run_two_groups(dry_run: bool) -> Result<()> {
    if dry_run {
        println!(
            "{}",
            json!({
                "workspaces": 2,
                "calls_gateway": false,
                "checks": [
                    "capabilities",
                    "observe",
                    "duplicate",
                    "finalize",
                    "continuous progress",
                    "scoped recall",
                    "foreign ID hidden"
                ]
            })
        );
        return Ok(());
    }

    let base = require_env("MEMSTATION_URL")?
        .trim_end_matches('/')
        .to_string();
    let run_id = format!("sample-{}", Uuid::new_v4());
    let now = Utc::now().to_rfc3339();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;

    let call = |group: &GroupSpec,
                method: reqwest::Method,
                path: String,
                body: Option<Value>,
                idem: &str| {
        let client = client.clone();
        let url = format!("{base}{path}");
        let auth = format!("Bearer {}", group.key);
        let ws = group.workspace.clone();
        let idem_owned = idem.to_string();
        async move {
            let mut req = client
                .request(method, &url)
                .header("Authorization", auth)
                .header("Content-Type", "application/json")
                .header("X-MemStation-Workspace", ws)
                .header("Idempotency-Key", idem_owned);
            if let Some(payload) = body {
                req = req.json(&payload);
            }
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            let parsed: Value = resp.json().await.unwrap_or(json!({}));
            Ok::<(u16, Value), anyhow::Error>((status, parsed))
        }
    };

    let mut groups: Vec<GroupSpec> = Vec::with_capacity(2);
    for (suffix, city) in [("A", "上海"), ("B", "北京")] {
        let mut group = GroupSpec {
            workspace: require_env(&format!("MEMSTATION_WORKSPACE_{suffix}"))?,
            key: require_env(&format!("MEMSTATION_KEY_{suffix}"))?,
            integration: require_env(&format!("MEMSTATION_INTEGRATION_{suffix}"))?,
            space: require_env(&format!("MEMSTATION_SOURCE_SPACE_{suffix}"))?,
            receipt_id: String::new(),
            message_id: String::new(),
        };

        let (code, probe) = call(
            &group,
            reqwest::Method::GET,
            "/api/v1/capabilities".into(),
            None,
            "",
        )
        .await?;
        if code != 200
            || str_field(&probe, "status") != "ready"
            || !bool_field(&probe["capabilities"], "independent_ingestion")
        {
            bail!("Independent ingestion unavailable for group {suffix} (status={code})");
        }

        let batch = json!({
            "workspace_id": group.workspace,
            "integration_id": group.integration,
            "external_space_id": group.space,
            "thread_id": run_id,
            "events": [{
                "event_id": run_id,
                "type": "message.created",
                "source_message_id": run_id,
                "source_revision": 1,
                "occurred_at": now,
                "speaker": {
                    "kind": "human",
                    "external_id": "sample-member",
                    "display_name": "同名"
                },
                "parts": [{
                    "type": "text",
                    "text": format!("我在{city}工作。")
                }]
            }]
        });

        let (code, receipt) = call(
            &group,
            reqwest::Method::POST,
            "/api/v1/events/batch".into(),
            Some(batch.clone()),
            &run_id,
        )
        .await?;
        if code != 202 {
            bail!("Event rejected for group {suffix} (status={code})");
        }
        let (code, duplicate) = call(
            &group,
            reqwest::Method::POST,
            "/api/v1/events/batch".into(),
            Some(batch),
            &run_id,
        )
        .await?;
        if code != 202 || str_field(&duplicate["events"][0], "status") != "duplicate" {
            bail!("Retry duplicated an event for group {suffix}");
        }

        group.receipt_id = str_field(&receipt, "id").to_string();
        group.message_id = str_field(&receipt["events"][0], "message_id").to_string();
        let window = str_field(&receipt["events"][0], "conversation_id").to_string();

        let (code, current) = call(
            &group,
            reqwest::Method::GET,
            format!("/api/v1/conversations/{window}"),
            None,
            "",
        )
        .await?;
        if code != 200 {
            bail!("Window unavailable for group {suffix} (status={code})");
        }

        let (code, _) = call(
            &group,
            reqwest::Method::POST,
            format!("/api/v1/conversations/{window}/finalize"),
            Some(json!({ "expected_revision": current["revision"] })),
            "",
        )
        .await?;
        if code != 202 {
            bail!("Finalization rejected for group {suffix} (status={code})");
        }

        groups.push(group);
    }

    if groups[0].workspace == groups[1].workspace {
        bail!("Two different workspaces required");
    }

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut pending: Vec<usize> = vec![0, 1];
    while !pending.is_empty() && Instant::now() < deadline {
        let mut next_pending = Vec::new();
        for idx in pending {
            let group = &groups[idx];
            let (code, progress) = call(
                group,
                reqwest::Method::GET,
                format!("/api/v1/ingestions/{}", group.receipt_id),
                None,
                "",
            )
            .await?;
            if code != 200 || has_truthy_field(&progress, "dead_letter") {
                bail!("Processing unavailable or in DLQ (status={code})");
            }
            if str_field(&progress, "status") != "complete" {
                next_pending.push(idx);
            }
        }
        pending = next_pending;
        if !pending.is_empty() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    if !pending.is_empty() {
        bail!("Processing deadline exceeded; inspect receipt/job status");
    }

    for i in 0..2 {
        let group = &groups[i];
        let foreign_msg = &groups[1 - i].message_id;
        let (code, _) = call(
            group,
            reqwest::Method::GET,
            format!("/api/v1/sources/{foreign_msg}"),
            None,
            "",
        )
        .await?;
        if code != 404 {
            bail!(
                "Foreign source must be invisible (expected 404, got {code}; source_read capability is required for this check)"
            );
        }

        let (code, result) = call(
            group,
            reqwest::Method::POST,
            "/api/v1/memory/search".into(),
            Some(json!({ "query": "同名的人在哪里工作？", "top_n": 5 })),
            "",
        )
        .await?;
        let memories = result["memories"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if code != 200 || memories.is_empty() {
            bail!(
                "No indexed memory returned for workspace {}",
                group.workspace
            );
        }
        if !memories
            .iter()
            .all(|rec| str_field(rec, "workspace_id") == group.workspace)
        {
            bail!(
                "Foreign recall result returned for workspace {}",
                group.workspace
            );
        }
    }

    println!(
        "{}",
        json!({
            "status": "passed",
            "run": run_id,
            "workspaces": 2,
            "mimic_joint_acceptance": false,
            "model_quality_claim": false
        })
    );
    Ok(())
}
