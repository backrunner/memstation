//! Pure-Rust evaluation preparation, summarization, sealing, and two-group integration checks.

mod event_read;
mod longmemeval_guard;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const PENDING_ERRORS: [&str; 2] = ["not executed", "attempt interrupted before completion"];

pub const LONGMEM_REVISION: &str = "98d7416c24c778c2fee6e6f3006e7a073259d48f";
pub const LONGMEM_SHA256: &str = "d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442";
pub const ARENA_REVISION: &str = "da1a37c8b19280e18627ca01cf368195a5e1d92e";

// ============================================================================
// CLI Subcommand Definitions
// ============================================================================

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
    /// Prepare or verify a single source-bound event reading on frozen evidence.
    EventRead(event_read::EventReadArgs),
    /// Estimate the best possible paired improvement from changed inputs, offline.
    LongmemevalPreflight(longmemeval_guard::PlanArgs),
    /// Check paired LongMemEval answers and visible evidence against two frozen controls.
    LongmemevalGuard(longmemeval_guard::GuardArgs),
    /// Run end-to-end LOCOMO or daily-chat ingestion, retrieval, answering, judging, or rescoring.
    LocomoPipeline(Box<EvalLocomoPipelineArgs>),
    /// Summarize a preregistered static-cohort retrieval profile without dropping failures.
    SummarizeProfile(SummarizeProfileArgs),
    /// Summarize a failure-enriched regression run (workers, latency, paired deltas, failures).
    SummarizeRegression(SummarizeRegressionArgs),
    /// Summarize every preallocated external-memory case (LongMemEval / MemoryArena), including failures.
    SummarizeExternal(SummarizeExternalArgs),
    /// Seal an external evaluation journal with SHA-256 digests after its process has exited.
    SealExternal(SealExternalArgs),
    /// Pin and prepare external evaluation inputs (LongMemEval-S / MemoryArena).
    PrepareExternal(PrepareExternalArgs),
    /// Freeze a failure-enriched diagnostic regression cohort from prior run outputs.
    PrepareRegression(PrepareRegressionArgs),
}

#[derive(Debug, Clone, Subcommand)]
pub enum IntegrationCommand {
    /// Exercise two preconfigured disposable workspaces via independent ingestion & scoped recall.
    TwoGroups(TwoGroupsArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SummarizeProfileArgs {
    #[arg(long)]
    pub profile: PathBuf,
    #[arg(long)]
    pub parent: PathBuf,
}

#[derive(Debug, Clone, Args)]
pub struct SummarizeRegressionArgs {
    #[arg(long)]
    pub run: PathBuf,
}

#[derive(Debug, Clone, Args)]
pub struct SummarizeExternalArgs {
    #[arg(long)]
    pub run: PathBuf,
}

#[derive(Debug, Clone, Args)]
pub struct SealExternalArgs {
    #[arg(long)]
    pub run: PathBuf,
    #[arg(long)]
    pub process_exit_code: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExternalTracks {
    All,
    Longmemeval,
    Memoryarena,
}

impl ExternalTracks {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Longmemeval => "longmemeval",
            Self::Memoryarena => "memoryarena",
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct PrepareExternalArgs {
    #[arg(long)]
    pub output: PathBuf,

    #[arg(long, value_enum, default_value_t = ExternalTracks::All)]
    pub tracks: ExternalTracks,

    #[arg(long)]
    pub longmemeval_path: Option<PathBuf>,

    #[arg(long, default_value_t = 6)]
    pub per_group: usize,

    /// Select every LongMemEval question instead of a per-group stratified sample.
    #[arg(long, default_value_t = false)]
    pub all_questions: bool,

    #[arg(long, default_value = "memstation-external-2026-10-27")]
    pub seed: String,

    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,

    /// Reuse an existing complete model-only control run for MemoryArena.
    #[arg(long, conflicts_with = "create_arena_baseline")]
    pub arena_baseline_run: Option<PathBuf>,

    /// Explicitly create a new model-only control for a separate model experiment.
    #[arg(long, default_value_t = false, conflicts_with = "arena_baseline_run")]
    pub create_arena_baseline: bool,
}

#[derive(Debug, Clone, Args)]
pub struct PrepareRegressionArgs {
    #[arg(long)]
    pub output: PathBuf,

    #[arg(long = "locomo-results", required = true)]
    pub locomo_results: Vec<PathBuf>,

    #[arg(long)]
    pub locomo_dataset: PathBuf,

    #[arg(long)]
    pub longmem_run: PathBuf,

    #[arg(long)]
    pub arena_run: PathBuf,

    #[arg(long, default_value = "memstation-failure-cohort-v1")]
    pub seed: String,
}

#[derive(Debug, Clone, Args)]
pub struct TwoGroupsArgs {
    /// Print the dry-run verification plan JSON without making HTTP calls.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
}

// ============================================================================
// Top-level Dispatchers
// ============================================================================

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
        EvalCommand::EventRead(args) => event_read::run(&args),
        EvalCommand::LongmemevalPreflight(args) => longmemeval_guard::inspect(&args),
        EvalCommand::LongmemevalGuard(args) => longmemeval_guard::run(&args),
        EvalCommand::LocomoPipeline(args) => {
            let _ = run_locomo_pipeline(&args).await?;
            Ok(())
        }
        EvalCommand::SummarizeProfile(args) => run_summarize_profile(&args.profile, &args.parent),
        EvalCommand::SummarizeRegression(args) => run_summarize_regression(&args.run),
        EvalCommand::SummarizeExternal(args) => run_summarize_external(&args.run),
        EvalCommand::SealExternal(args) => {
            let count = seal_external_run(&args.run, args.process_exit_code)?;
            println!(
                "Sealed {count} complete case journals: {}",
                args.run
                    .canonicalize()
                    .unwrap_or(args.run)
                    .join("sealed.json")
                    .display()
            );
            Ok(())
        }
        EvalCommand::PrepareExternal(args) => prepare_external_run(&args).await,
        EvalCommand::PrepareRegression(args) => prepare_regression_run(&args),
    }
}

pub async fn run_integration(cmd: IntegrationCommand) -> Result<()> {
    match cmd {
        IntegrationCommand::TwoGroups(args) => run_two_groups(args.dry_run).await,
    }
}

// ============================================================================
// Shared Helpers
// ============================================================================

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_sha256(path: &Path) -> Result<String> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(sha256_hex(&raw))
}

fn read_json_file(path: &Path) -> Result<Value> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&raw).with_context(|| format!("parse JSON {}", path.display()))
}

fn is_pending_error(err: &str) -> bool {
    PENDING_ERRORS.contains(&err)
}

fn percentile_95(values: &[f64]) -> Option<f64> {
    let mut positive: Vec<f64> = values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if positive.is_empty() {
        return None;
    }
    positive.sort_by(|a, b| a.total_cmp(b));
    let idx = ((positive.len() as f64) * 0.95).ceil() as usize;
    positive.get(idx.saturating_sub(1)).copied()
}

fn json_number_opt(val: Option<f64>) -> Value {
    match val {
        None => Value::Null,
        Some(v) => {
            if v.fract() == 0.0 && v >= (i64::MIN as f64) && v <= (i64::MAX as f64) {
                json!(v as i64)
            } else {
                json!(v)
            }
        }
    }
}

fn str_field<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

fn bool_field(obj: &Value, key: &str) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn f64_field(obj: &Value, key: &str) -> f64 {
    obj.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn i64_field(obj: &Value, key: &str) -> i64 {
    obj.get(key).and_then(Value::as_i64).unwrap_or(0)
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

fn json_id_string(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn create_private_dir(path: &Path, exist_ok: bool) -> Result<()> {
    if exist_ok {
        fs::create_dir_all(path).with_context(|| format!("create dir {}", path.display()))?;
    } else {
        fs::create_dir(path).with_context(|| format!("create fresh dir {}", path.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_json(path: &Path, value: &Value, exclusive: bool) -> Result<()> {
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

// ============================================================================
// 1. summarize-profile
// ============================================================================

fn profile_row_correct(row: &Value) -> bool {
    let ans = &row["answer"];
    bool_field(row, "qa")
        && bool_field(ans, "judged")
        && bool_field(ans, "correct")
        && str_field(ans, "error").is_empty()
}

pub fn profile_expected_cases(
    parent_plan: &Value,
    profile_plan: &Value,
) -> Result<BTreeMap<String, (String, String, String, String)>> {
    let mut cases = BTreeMap::new();
    let variants = profile_plan["variants"]
        .as_array()
        .ok_or_else(|| anyhow!("profile_plan.variants missing"))?;
    let modes = profile_plan["modes"]
        .as_array()
        .ok_or_else(|| anyhow!("profile_plan.modes missing"))?;

    for kind in ["locomo", "longmemeval"] {
        let selected_list = parent_plan["selection"][kind]
            .as_array()
            .ok_or_else(|| anyhow!("parent plan missing selection.{kind}"))?;
        for selected in selected_list {
            let qid = str_field(selected, "id");
            let group = if kind == "locomo" {
                format!("locomo-{}", str_field(selected, "sample_id"))
            } else {
                format!("longmemeval-{qid}")
            };
            let dataset = if kind == "locomo" {
                "locomo"
            } else {
                "longmemeval_s"
            };
            for variant in variants {
                let vname = str_field(variant, "name");
                for mode_val in modes {
                    let mode = mode_val.as_str().unwrap_or("");
                    let key_input = format!("{group}\0{qid}\0{vname}\0{mode}");
                    let filename = format!("{}.json", sha256_hex(key_input.as_bytes()));
                    if cases.contains_key(&filename) {
                        bail!("Duplicate static profile case");
                    }
                    cases.insert(
                        filename,
                        (
                            dataset.to_string(),
                            qid.to_string(),
                            vname.to_string(),
                            mode.to_string(),
                        ),
                    );
                }
            }
        }
    }
    Ok(cases)
}

pub fn summarize_profile_rows(rows: &[Value]) -> (Value, Value) {
    let mut buckets: BTreeMap<(String, String, String), Vec<&Value>> = BTreeMap::new();
    for row in rows {
        buckets
            .entry((
                str_field(row, "dataset").to_string(),
                str_field(row, "variant").to_string(),
                str_field(row, "mode").to_string(),
            ))
            .or_default()
            .push(row);
    }

    let mut datasets_map: Map<String, Value> = Map::new();
    for ((dataset, variant, mode), values) in &buckets {
        let attempted: Vec<&Value> = values
            .iter()
            .copied()
            .filter(|r| !is_pending_error(str_field(&r["answer"], "error")))
            .collect();
        let qa: Vec<&Value> = values
            .iter()
            .copied()
            .filter(|r| bool_field(r, "qa"))
            .collect();
        let correct_count = qa.iter().filter(|r| profile_row_correct(r)).count();
        let accuracy = if qa.is_empty() {
            Value::Null
        } else {
            json!((correct_count as f64) / (qa.len() as f64))
        };

        let times: Vec<&Map<String, Value>> = attempted
            .iter()
            .filter_map(|r| {
                r.get("retrieval")
                    .and_then(|ret| ret.get("timings"))
                    .and_then(Value::as_object)
            })
            .filter(|m| !m.is_empty())
            .collect();
        let mut phase_p95 = Map::new();
        if let Some(first) = times.first() {
            for key in first.keys() {
                let vals: Vec<f64> = times
                    .iter()
                    .filter_map(|m| m.get(key).and_then(Value::as_f64))
                    .collect();
                phase_p95.insert(key.clone(), json_number_opt(percentile_95(&vals)));
            }
        }

        let search_vals: Vec<f64> = attempted
            .iter()
            .map(|r| f64_field(&r["answer"], "search_millis"))
            .collect();
        let rerank_bytes: Vec<f64> = attempted
            .iter()
            .map(|r| {
                r["answer"]
                    .get("rerank")
                    .map(|rr| f64_field(rr, "input_bytes"))
                    .unwrap_or(0.0)
            })
            .collect();
        let reader_vals: Vec<f64> = attempted
            .iter()
            .map(|r| f64_field(&r["answer"], "read_millis"))
            .collect();
        let context_bytes: Vec<f64> = attempted
            .iter()
            .map(|r| str_field(&r["answer"], "context").len() as f64)
            .collect();

        let coverage: Vec<&Value> = values
            .iter()
            .copied()
            .filter_map(|r| r.get("source_recall").filter(|v| v.is_object()))
            .collect();
        let retrieved_all = coverage
            .iter()
            .filter(|c| (f64_field(c, "retrieved_recall") - 1.0).abs() < 1e-12)
            .count();
        let admitted_all = coverage
            .iter()
            .filter(|c| (f64_field(c, "admitted_recall") - 1.0).abs() < 1e-12)
            .count();

        let exec_errors = attempted
            .iter()
            .filter(|r| !str_field(&r["answer"], "error").is_empty())
            .count();

        let entry = json!({
            "expected_searches": values.len(),
            "completed": attempted.len(),
            "expected_qa": qa.len(),
            "correct": correct_count,
            "accuracy": accuracy,
            "execution_errors": exec_errors,
            "search_p95_ms": json_number_opt(percentile_95(&search_vals)),
            "phase_p95_ms": Value::Object(phase_p95),
            "rerank_input_bytes_p95": json_number_opt(percentile_95(&rerank_bytes)),
            "reader_p95_ms": json_number_opt(percentile_95(&reader_vals)),
            "context_bytes_p95": json_number_opt(percentile_95(&context_bytes)),
            "source_provenance": {
                "questions": coverage.len(),
                "retrieved_all": retrieved_all,
                "admitted_all": admitted_all,
            }
        });

        let ds_obj = datasets_map
            .entry(dataset.clone())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .unwrap();
        let var_obj = ds_obj
            .entry(variant.clone())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .unwrap();
        var_obj.insert(mode.clone(), entry);
    }

    let lookup: HashMap<(String, String, String, String), &Value> = rows
        .iter()
        .map(|r| {
            (
                (
                    str_field(r, "dataset").to_string(),
                    str_field(r, "question_id").to_string(),
                    str_field(r, "variant").to_string(),
                    str_field(r, "mode").to_string(),
                ),
                r,
            )
        })
        .collect();

    let mut pair_counts: BTreeMap<String, BTreeMap<String, BTreeMap<&'static str, usize>>> =
        BTreeMap::new();
    for row in rows {
        let variant = str_field(row, "variant");
        if variant == "4b-50" || !bool_field(row, "qa") {
            continue;
        }
        let dataset = str_field(row, "dataset");
        let qid = str_field(row, "question_id");
        let mode = str_field(row, "mode");
        let Some(&base) = lookup.get(&(
            dataset.to_string(),
            qid.to_string(),
            "4b-50".to_string(),
            mode.to_string(),
        )) else {
            continue;
        };
        if is_pending_error(str_field(&row["answer"], "error"))
            || is_pending_error(str_field(&base["answer"], "error"))
        {
            continue;
        }
        let counts = pair_counts
            .entry(dataset.to_string())
            .or_default()
            .entry(format!("{variant}:{mode}"))
            .or_default();
        *counts.entry("pairs").or_insert(0) += 1;
        let row_ok = profile_row_correct(row);
        let base_ok = profile_row_correct(base);
        *counts.entry("gains").or_insert(0) += usize::from(row_ok && !base_ok);
        *counts.entry("regressions").or_insert(0) += usize::from(base_ok && !row_ok);
        if str_field(&row["answer"], "context_sha256")
            == str_field(&base["answer"], "context_sha256")
        {
            *counts
                .entry("identical_context_grade_disagreements")
                .or_insert(0) += usize::from(row_ok != base_ok);
        }
    }

    let mut pairs_json = Map::new();
    for (ds, vm) in pair_counts {
        let mut inner = Map::new();
        for (k, counts) in vm {
            let mut c_map = Map::new();
            for (ck, cv) in counts {
                c_map.insert(ck.to_string(), json!(cv));
            }
            inner.insert(k, Value::Object(c_map));
        }
        pairs_json.insert(ds, Value::Object(inner));
    }

    (Value::Object(datasets_map), Value::Object(pairs_json))
}

pub fn run_summarize_profile(profile_dir: &Path, parent_dir: &Path) -> Result<()> {
    let raw_parent = fs::read(parent_dir.join("manifest.json"))
        .with_context(|| format!("read {}", parent_dir.join("manifest.json").display()))?;
    let parent: Value = serde_json::from_slice(&raw_parent)?;
    let manifest = read_json_file(&profile_dir.join("manifest.json"))?;

    if sha256_hex(&raw_parent) != str_field(&manifest, "parent_manifest_sha256") {
        bail!("Profile refers to another parent corpus");
    }

    let expected = profile_expected_cases(&parent["plan"], &manifest["profile_plan"])?;
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in fs::read_dir(profile_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.len() == 64)
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            files.insert(name.to_string(), path);
        }
    }

    let expected_keys: BTreeSet<&String> = expected.keys().collect();
    let actual_keys: BTreeSet<&String> = files.keys().collect();
    let expected_searches = manifest["expected_searches"].as_u64().unwrap_or(0) as usize;
    if actual_keys != expected_keys || expected.len() != expected_searches {
        bail!("Missing or unexpected files; refusing a reduced profile denominator");
    }

    let qa_modes: HashSet<String> = manifest["profile_plan"]["qa_modes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut rows = Vec::with_capacity(expected.len());
    for (name, identity) in &expected {
        let row = read_json_file(&files[name])?;
        let actual_id = (
            str_field(&row, "dataset").to_string(),
            str_field(&row, "question_id").to_string(),
            str_field(&row, "variant").to_string(),
            str_field(&row, "mode").to_string(),
        );
        if actual_id != *identity {
            bail!("Profile identity mismatch for {name}");
        }
        if bool_field(&row, "qa") != qa_modes.contains(str_field(&row, "mode")) {
            bail!("Changed QA denominator");
        }
        let ans = &row["answer"];
        let ctx_sha = str_field(ans, "context_sha256");
        if !ctx_sha.is_empty() && sha256_hex(str_field(ans, "context").as_bytes()) != ctx_sha {
            bail!("Profile context digest mismatch");
        }
        rows.push(row);
    }

    let expected_qa = manifest["expected_qa"].as_u64().unwrap_or(0) as usize;
    if rows.iter().filter(|r| bool_field(r, "qa")).count() != expected_qa {
        bail!("Changed QA denominator");
    }

    let (metrics, pairs) = summarize_profile_rows(&rows);
    let complete = profile_dir.join("completion.json").exists()
        && rows
            .iter()
            .all(|r| !is_pending_error(str_field(&r["answer"], "error")));

    let report = json!({
        "completed": complete,
        "expected_searches": rows.len(),
        "expected_qa": expected_qa,
        "datasets": metrics,
        "paired_vs_new_4b50_baseline": pairs,
        "interpretation": "Every static development question, fixed worker corpus, SELECT-only role, warm content cache, sequential model requests. Smaller candidate limits also change first-stage prefetch. New baseline QA exposes inference/judge variation; provenance overlap does not prove semantic completeness. Not a full benchmark, held-out result, cold latency or production SLO."
    });

    let failures: Vec<Value> = rows
        .into_iter()
        .filter(|r| {
            bool_field(r, "qa")
                && !is_pending_error(str_field(&r["answer"], "error"))
                && !profile_row_correct(r)
        })
        .collect();

    let out = profile_dir.join("reports");
    create_private_dir(&out, true)?;
    write_private_json(&out.join("summary.json"), &report, false)?;
    write_private_json(&out.join("failures.json"), &Value::Array(failures), false)?;

    println!(
        "Profile searches: {} QA: {} completed: {}",
        expected.len(),
        expected_qa,
        complete
    );
    println!("Report: {}", out.display());
    Ok(())
}

// ============================================================================
// 2. summarize-regression
// ============================================================================

fn regression_successful(row: &Value) -> bool {
    let a = &row["answer"];
    bool_field(a, "judged")
        && bool_field(a, "correct")
        && str_field(a, "error").is_empty()
        && str_field(a, "memory_write_error").is_empty()
}

pub fn regression_expected_cases(
    plan: &Value,
) -> Result<BTreeMap<String, (String, String, String, String)>> {
    let mut cases = BTreeMap::new();
    let modes: Vec<&str> = plan["modes"]
        .as_array()
        .ok_or_else(|| anyhow!("plan.modes missing"))?
        .iter()
        .filter_map(Value::as_str)
        .collect();

    for kind in ["locomo", "longmemeval"] {
        let rows = plan["selection"][kind]
            .as_array()
            .ok_or_else(|| anyhow!("plan.selection.{kind} missing"))?;
        for row in rows {
            let id = str_field(row, "id");
            let group = if kind == "locomo" {
                format!("locomo-{}", str_field(row, "sample_id"))
            } else {
                format!("longmemeval-{id}")
            };
            let dataset = if kind == "locomo" {
                "locomo"
            } else {
                "longmemeval_s"
            };
            for &mode in &modes {
                let key = format!(
                    "{}.json",
                    sha256_hex(format!("{group}\0{id}\0{mode}").as_bytes())
                );
                cases.insert(
                    key,
                    (
                        dataset.to_string(),
                        group.clone(),
                        id.to_string(),
                        mode.to_string(),
                    ),
                );
            }
        }
    }

    if let Some(arena_rows) = plan["selection"]["arena"].as_array() {
        for row in arena_rows {
            let id = str_field(row, "id");
            let dataset = str_field(row, "dataset");
            let steps = row["steps"].as_u64().unwrap_or(0) as usize;
            for i in 0..steps {
                let question = format!("{id}-step-{}", i + 1);
                for &mode in &modes {
                    let key = format!(
                        "{}.json",
                        sha256_hex(format!("{id}\0{question}\0{mode}").as_bytes())
                    );
                    cases.insert(
                        key,
                        (
                            dataset.to_string(),
                            id.to_string(),
                            question.clone(),
                            mode.to_string(),
                        ),
                    );
                }
            }
        }
    }

    let expected_answers = plan["expected_answers"].as_u64().unwrap_or(0) as usize;
    if cases.len() != expected_answers {
        bail!("Selection changed the expected denominator");
    }
    Ok(cases)
}

pub fn summarize_regression_rows(rows: &[Value]) -> Value {
    let mut groups: BTreeMap<(String, String), Vec<&Value>> = BTreeMap::new();
    for row in rows {
        groups
            .entry((
                str_field(row, "dataset").to_string(),
                str_field(row, "mode").to_string(),
            ))
            .or_default()
            .push(row);
    }

    let mut result = Map::new();
    for ((dataset, mode), group) in &groups {
        let completed: Vec<&Value> = group
            .iter()
            .copied()
            .filter(|r| !is_pending_error(str_field(&r["answer"], "error")))
            .collect();
        let mut errors_counter: BTreeMap<String, usize> = BTreeMap::new();
        for r in &completed {
            let err = str_field(&r["answer"], "error");
            if !err.is_empty() {
                *errors_counter.entry(err.to_string()).or_insert(0) += 1;
            }
        }
        let exec_errors: usize = errors_counter.values().sum();
        let correct_count = group.iter().filter(|r| regression_successful(r)).count();
        let qa_before_write = group
            .iter()
            .filter(|r| {
                let a = &r["answer"];
                bool_field(a, "correct")
                    && bool_field(a, "judged")
                    && str_field(a, "error").is_empty()
            })
            .count();
        let reused_count = group
            .iter()
            .filter(|r| has_truthy_field(r, "reused_baseline"))
            .count();
        let current: Vec<&Value> = group
            .iter()
            .copied()
            .filter(|r| !has_truthy_field(r, "reused_baseline"))
            .collect();

        let current_read: Vec<f64> = completed
            .iter()
            .filter(|r| !has_truthy_field(r, "reused_baseline"))
            .map(|r| f64_field(&r["answer"], "read_millis"))
            .collect();
        let hist_read: Vec<f64> = completed
            .iter()
            .filter(|r| has_truthy_field(r, "reused_baseline"))
            .map(|r| f64_field(&r["answer"], "read_millis"))
            .collect();
        let search_ms: Vec<f64> = completed
            .iter()
            .map(|r| f64_field(&r["answer"], "search_millis"))
            .collect();
        let rerank_bytes: Vec<f64> = completed
            .iter()
            .map(|r| {
                r["answer"]
                    .get("rerank")
                    .map(|rr| f64_field(rr, "input_bytes"))
                    .unwrap_or(0.0)
            })
            .collect();
        let evidence_ms: Vec<f64> = completed
            .iter()
            .map(|r| f64_field(r, "evidence_millis"))
            .collect();

        let sum_usage = |prefix: &str| -> Value {
            let mut m = Map::new();
            let field = format!("{prefix}_usage");
            for key in ["input_tokens", "output_tokens", "total_tokens"] {
                let total: i64 = current
                    .iter()
                    .map(|r| i64_field(&r["answer"][&field], key))
                    .sum();
                m.insert(key.to_string(), json!(total));
            }
            Value::Object(m)
        };

        let timed: Vec<&Map<String, Value>> = completed
            .iter()
            .filter_map(|r| r.get("search_timings").and_then(Value::as_object))
            .filter(|m| !m.is_empty())
            .collect();
        let mut phase_p95 = Map::new();
        if let Some(first) = timed.first() {
            for key in first.keys() {
                let vals: Vec<f64> = timed
                    .iter()
                    .filter_map(|m| m.get(key).and_then(Value::as_f64))
                    .collect();
                phase_p95.insert(key.clone(), json_number_opt(percentile_95(&vals)));
            }
        }

        let recalls: Vec<&Value> = group
            .iter()
            .copied()
            .filter_map(|r| r.get("source_recall").filter(|v| v.is_object()))
            .collect();
        let mean_retrieved = if recalls.is_empty() {
            Value::Null
        } else {
            let s: f64 = recalls
                .iter()
                .map(|v| f64_field(v, "retrieved_recall"))
                .sum();
            json!(s / (recalls.len() as f64))
        };
        let mean_admitted = if recalls.is_empty() {
            Value::Null
        } else {
            let s: f64 = recalls
                .iter()
                .map(|v| f64_field(v, "admitted_recall"))
                .sum();
            json!(s / (recalls.len() as f64))
        };

        let mut by_prior: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for r in group {
            let entry = by_prior
                .entry(str_field(r, "prior_status").to_string())
                .or_insert((0, 0));
            entry.0 += 1;
            if regression_successful(r) {
                entry.1 += 1;
            }
        }
        let mut by_prior_json = Map::new();
        for (k, (exp, cor)) in by_prior {
            by_prior_json.insert(k, json!({ "expected": exp, "correct": cor }));
        }

        let mut entry = json!({
            "expected": group.len(),
            "completed": completed.len(),
            "judged": group.iter().filter(|r| bool_field(&r["answer"], "judged")).count(),
            "correct": correct_count,
            "qa_correct_before_memory_write": qa_before_write,
            "accuracy": (correct_count as f64) / (group.len() as f64),
            "execution_errors": exec_errors,
            "memory_write_errors": group.iter().filter(|r| !str_field(&r["answer"], "memory_write_error").is_empty()).count(),
            "error_types": errors_counter,
            "reused_baseline_answers": reused_count,
            "reader_p95_millis": json_number_opt(percentile_95(&current_read)),
            "historical_reader_p95_millis": json_number_opt(percentile_95(&hist_read)),
            "search_p95_millis_including_queue": json_number_opt(percentile_95(&search_ms)),
            "rerank_input_bytes_p95": json_number_opt(percentile_95(&rerank_bytes)),
            "evidence_p95_millis": json_number_opt(percentile_95(&evidence_ms)),
            "omitted_records": group.iter().map(|r| i64_field(&r["answer"], "omitted_context_records")).sum::<i64>(),
            "reader_tokens": sum_usage("reader"),
            "judge_tokens": sum_usage("judge"),
            "phase_p95_millis": Value::Object(phase_p95),
            "source_provenance_recall": {
                "questions": recalls.len(),
                "retrieved_all": recalls.iter().filter(|v| (f64_field(v, "retrieved_recall") - 1.0).abs() < 1e-12).count(),
                "admitted_all": recalls.iter().filter(|v| (f64_field(v, "admitted_recall") - 1.0).abs() < 1e-12).count(),
                "mean_retrieved_recall": mean_retrieved,
                "mean_admitted_recall": mean_admitted,
                "interpretation": "Annotated turn/session provenance overlap, not semantic completeness of a paraphrase."
            },
            "by_prior_status": Value::Object(by_prior_json),
        });

        if dataset.starts_with("formal_reasoning_") {
            let mut chains: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
            for r in group {
                chains
                    .entry(str_field(r, "group").to_string())
                    .or_default()
                    .push(r);
            }
            let final_ok = chains
                .values()
                .filter(|vals| {
                    vals.iter()
                        .max_by_key(|r| i64_field(&r["answer"], "index"))
                        .is_some_and(|last| regression_successful(last))
                })
                .count();
            let all_ok = chains
                .values()
                .filter(|vals| vals.iter().all(|r| regression_successful(r)))
                .count();
            let macro_sum: f64 = chains
                .values()
                .map(|vals| {
                    let ok = vals.iter().filter(|r| regression_successful(r)).count();
                    (ok as f64) / (vals.len() as f64)
                })
                .sum();
            let obj = entry.as_object_mut().unwrap();
            obj.insert("tasks".into(), json!(chains.len()));
            obj.insert("final_subtask_success".into(), json!(final_ok));
            obj.insert("all_subtasks_success".into(), json!(all_ok));
            obj.insert(
                "macro_progress".into(),
                json!(macro_sum / (chains.len() as f64)),
            );
        }

        let ds_obj = result
            .entry(dataset.clone())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .unwrap();
        ds_obj.insert(mode.clone(), entry);
    }

    Value::Object(result)
}

pub fn run_summarize_regression(run_dir: &Path) -> Result<()> {
    let root = run_dir
        .canonicalize()
        .unwrap_or_else(|_| run_dir.to_path_buf());
    let manifest = read_json_file(&root.join("manifest.json"))?;
    let plan = &manifest["plan"];
    let expected = regression_expected_cases(plan)?;

    let mut paths: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in fs::read_dir(root.join("answers"))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            paths.insert(name.to_string(), path);
        }
    }

    let expected_keys: BTreeSet<&String> = expected.keys().collect();
    let actual_keys: BTreeSet<&String> = paths.keys().collect();
    if actual_keys != expected_keys {
        bail!("Missing or unexpected answer files; refusing a reduced denominator");
    }

    let mut rows = Vec::with_capacity(expected.len());
    for (name, key) in &expected {
        let row = read_json_file(&paths[name])?;
        let actual = (
            str_field(&row, "dataset").to_string(),
            str_field(&row, "group").to_string(),
            str_field(&row, "question_id").to_string(),
            str_field(&row, "mode").to_string(),
        );
        if actual != *key {
            bail!("Answer identity mismatch for {name}");
        }
        let a = &row["answer"];
        let ctx_sha = str_field(a, "context_sha256");
        if !ctx_sha.is_empty() && sha256_hex(str_field(a, "context").as_bytes()) != ctx_sha {
            bail!("Answer context digest mismatch");
        }
        rows.push(row);
    }

    let metrics = summarize_regression_rows(&rows);
    let lookup: HashMap<(String, String, String), &Value> = rows
        .iter()
        .map(|r| {
            (
                (
                    str_field(r, "dataset").to_string(),
                    str_field(r, "question_id").to_string(),
                    str_field(r, "mode").to_string(),
                ),
                r,
            )
        })
        .collect();

    let mut paired_counts: BTreeMap<String, BTreeMap<String, BTreeMap<&'static str, usize>>> =
        BTreeMap::new();
    for row in &rows {
        let mode = str_field(row, "mode");
        if mode != "derived" && mode != "combined" {
            continue;
        }
        let dataset = str_field(row, "dataset");
        let qid = str_field(row, "question_id");
        for baseline in ["none", "raw"] {
            let Some(&other) =
                lookup.get(&(dataset.to_string(), qid.to_string(), baseline.to_string()))
            else {
                continue;
            };
            if is_pending_error(str_field(&row["answer"], "error"))
                || is_pending_error(str_field(&other["answer"], "error"))
            {
                continue;
            }
            let counts = paired_counts
                .entry(dataset.to_string())
                .or_default()
                .entry(format!("{mode}_vs_{baseline}"))
                .or_default();
            let row_ok = regression_successful(row);
            let other_ok = regression_successful(other);
            *counts.entry("pairs").or_insert(0) += 1;
            *counts.entry("gains").or_insert(0) += usize::from(row_ok && !other_ok);
            *counts.entry("regressions").or_insert(0) += usize::from(other_ok && !row_ok);
            if str_field(&row["answer"], "context_sha256")
                == str_field(&other["answer"], "context_sha256")
            {
                *counts
                    .entry("identical_context_grade_disagreements")
                    .or_insert(0) += usize::from(row_ok != other_ok);
            }
        }
    }

    let mut paired_json = Map::new();
    for (ds, inner) in paired_counts {
        let mut inner_map = Map::new();
        for (k, counts) in inner {
            let mut cm = Map::new();
            for (ck, cv) in counts {
                cm.insert(ck.to_string(), json!(cv));
            }
            inner_map.insert(k, Value::Object(cm));
        }
        paired_json.insert(ds, Value::Object(inner_map));
    }

    let mut worker_attempts: BTreeMap<String, usize> = BTreeMap::new();
    let mut stages = Vec::new();
    let worker_dir = root.join("worker");
    if worker_dir.is_dir() {
        for entry in fs::read_dir(&worker_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let value = read_json_file(&path)?;
            if let Some(attempts) = value.get("attempts").and_then(Value::as_array) {
                for a in attempts {
                    let suffix = if str_field(a, "error").is_empty() {
                        ".completed_attempt"
                    } else {
                        ".failed_attempt"
                    };
                    let key = format!("{}{suffix}", str_field(a, "type"));
                    *worker_attempts.entry(key).or_insert(0) += 1;
                }
            } else if value.get("session_id").is_some() {
                stages.push(json!({
                    "session_id": value["session_id"],
                    "conversation_id": value["conversation_id"],
                    "error": str_field(&value, "error"),
                }));
            }
        }
    }

    let stage_failures: Vec<Value> = stages
        .iter()
        .filter(|s| !str_field(s, "error").is_empty())
        .cloned()
        .collect();
    let failures: Vec<Value> = rows
        .iter()
        .filter(|r| {
            !is_pending_error(str_field(&r["answer"], "error")) && !regression_successful(r)
        })
        .cloned()
        .collect();

    let all_completed = metrics.as_object().is_some_and(|ds_map| {
        ds_map.values().all(|modes| {
            modes.as_object().is_some_and(|m_map| {
                m_map
                    .values()
                    .all(|v| i64_field(v, "completed") == i64_field(v, "expected"))
            })
        })
    });
    let completion_path = root.join("completion.json");
    let complete = completion_path.exists()
        && !read_json_file(&completion_path)
            .ok()
            .and_then(|v| v.get("cancelled").and_then(Value::as_bool))
            .unwrap_or(true)
        && all_completed;

    let report = json!({
        "scope": plan["scope"],
        "expected_answers": plan["expected_answers"],
        "pipeline_completed": complete,
        "datasets": metrics,
        "paired": Value::Object(paired_json),
        "worker_attempts": worker_attempts,
        "worker_sessions": stages.len(),
        "worker_stage_failures": stage_failures,
        "baseline_policy": "Arena none is a historical model-only control; reused usage is excluded from current reader/judge token totals. Token/prompt differences prevent same-budget causal attribution.",
        "interpretation": "Fixed failure-enriched development set, same-family judge; original/derived corpus and real worker processing; not held-out/full benchmark/SOTA. Concurrent direct-channel times overlap. Search latency includes reranker queue; content-only embedding cache may be warm."
    });

    let out = root.join("reports");
    create_private_dir(&out, true)?;
    write_private_json(&out.join("summary.json"), &report, false)?;
    write_private_json(&out.join("failures.json"), &Value::Array(failures), false)?;

    if let Some(ds_map) = report["datasets"].as_object() {
        for (dataset, modes) in ds_map {
            if let Some(m_map) = modes.as_object() {
                for (mode, v) in m_map {
                    println!(
                        "{dataset} {mode}: {}/{}, completed={}, errors={}, search_p95_ms={}",
                        i64_field(v, "correct"),
                        i64_field(v, "expected"),
                        i64_field(v, "completed"),
                        i64_field(v, "execution_errors"),
                        v["search_p95_millis_including_queue"],
                    );
                }
            }
        }
    }
    println!("Report: {}", out.display());
    Ok(())
}

// ============================================================================
// 3. summarize-external & seal-external
// ============================================================================

fn external_answer_successful(answer: &Value) -> bool {
    bool_field(answer, "correct")
        && bool_field(answer, "judged")
        && str_field(answer, "error").is_empty()
        && str_field(answer, "memory_write_error").is_empty()
}

fn read_verified_source_json(entry: &Value, lines: bool) -> Result<Vec<Value>> {
    let path = Path::new(str_field(entry, "path"));
    let raw = fs::read(path).with_context(|| format!("read source {}", path.display()))?;
    if sha256_hex(&raw) != str_field(entry, "sha256") {
        bail!("Input provenance mismatch");
    }
    if lines {
        let text = String::from_utf8(raw)?;
        let mut out = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                out.push(serde_json::from_str(trimmed)?);
            }
        }
        Ok(out)
    } else {
        let parsed: Value = serde_json::from_slice(&raw)?;
        parsed
            .as_array()
            .cloned()
            .ok_or_else(|| anyhow!("expected JSON array in {}", path.display()))
    }
}

pub type ExternalExpectedMap = BTreeMap<(String, String, String), usize>;
pub type ExternalReferenceMap = HashMap<String, Value>;

pub fn external_expected_jobs(plan: &Value) -> Result<(ExternalExpectedMap, ExternalReferenceMap)> {
    let mut expected: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    let mut references: HashMap<String, Value> = HashMap::new();

    if let Some(lm) = plan.get("longmemeval").filter(|v| v.is_object()) {
        let selected: BTreeSet<String> = lm["question_ids"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !selected.is_empty() {
            for row in read_verified_source_json(lm, false)? {
                let qid = str_field(&row, "question_id").to_string();
                if selected.contains(&qid) {
                    references.insert(qid, row);
                }
            }
            if references.len() != selected.len() {
                bail!("Missing or repeated LongMemEval selection");
            }
            for qid in &selected {
                for mode in ["memory", "none"] {
                    expected.insert(("longmemeval_s".into(), qid.clone(), mode.into()), 1);
                }
            }
        }
    }

    if let Some(arena_list) = plan.get("arena").and_then(Value::as_array) {
        for entry in arena_list {
            let name = str_field(entry, "name");
            for task in read_verified_source_json(entry, true)? {
                let tid = json_id_string(&task["id"]);
                let q_len = task["questions"].as_array().map(Vec::len).unwrap_or(0);
                for mode in ["memory", "none"] {
                    let key = (name.to_string(), format!("{name}-{tid}"), mode.to_string());
                    if expected.contains_key(&key) {
                        bail!("Duplicate arena task");
                    }
                    expected.insert(key, q_len);
                }
            }
        }
    }

    Ok((expected, references))
}

fn parse_session_occurrence_id(document_id: &str, haystack: &[Value]) -> Result<String> {
    let Some((_, suffix)) = document_id.rsplit_once('-') else {
        bail!("Session record has no source occurrence: {document_id}");
    };
    if suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit()) {
        bail!("Session record has no source occurrence: {document_id}");
    }
    let one_based: usize = suffix
        .parse()
        .map_err(|_| anyhow!("Session record has no source occurrence: {document_id}"))?;
    if one_based == 0 || one_based > haystack.len() {
        bail!("Session occurrence outside original history: {document_id}");
    }
    Ok(json_id_string(&haystack[one_based - 1]))
}

pub fn external_official_sessions(
    jobs: &[Value],
    references: &HashMap<String, Value>,
) -> Result<Value> {
    let rows: Vec<&Value> = jobs
        .iter()
        .filter(|job| {
            str_field(job, "dataset") == "longmemeval_s"
                && str_field(job, "mode") == "memory"
                && !str_field(job, "id").ends_with("_abs")
        })
        .collect();

    let mut measured = 0usize;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut admitted = 0.0f64;
    let mut admitted_all = 0usize;

    for job in &rows {
        let Some(answer) = job["answers"].as_array().and_then(|a| a.first()) else {
            continue;
        };
        if !has_truthy_field(answer, "search") {
            continue;
        }
        let reference = references
            .get(str_field(job, "id"))
            .ok_or_else(|| anyhow!("missing reference for {}", str_field(job, "id")))?;
        let gold: HashSet<String> = reference["answer_session_ids"]
            .as_array()
            .map(|a| a.iter().map(json_id_string).collect())
            .unwrap_or_default();
        if gold.is_empty() {
            bail!("Answerable question has no evidence sessions");
        }
        let haystack = reference["haystack_session_ids"]
            .as_array()
            .ok_or_else(|| anyhow!("missing haystack_session_ids"))?;

        let results = answer["search"]["results"]
            .as_array()
            .ok_or_else(|| anyhow!("missing search.results"))?;
        let mut ranked = Vec::with_capacity(results.len());
        for item in results {
            let doc_id = str_field(&item["document"], "id");
            ranked.push(parse_session_occurrence_id(doc_id, haystack)?);
        }

        measured += 1;
        for k in [1usize, 3, 5, 10] {
            let recalled: HashSet<String> = ranked.iter().take(k).cloned().collect();
            let any_hit = gold.iter().any(|g| recalled.contains(g));
            let all_hit = gold.iter().all(|g| recalled.contains(g));
            *counts.entry(format!("recall_any_at_{k}")).or_insert(0) += usize::from(any_hit);
            *counts.entry(format!("recall_all_at_{k}")).or_insert(0) += usize::from(all_hit);
        }

        let mut admitted_ids: HashSet<String> = HashSet::new();
        if let Some(src_ids) = answer.get("source_ids").and_then(Value::as_array) {
            for val in src_ids {
                if let Some(s) = val.as_str() {
                    admitted_ids.insert(parse_session_occurrence_id(s, haystack)?);
                }
            }
        }
        let overlap = gold.iter().filter(|g| admitted_ids.contains(*g)).count();
        admitted += (overlap as f64) / (gold.len() as f64);
        if gold.iter().all(|g| admitted_ids.contains(g)) {
            admitted_all += 1;
        }
    }

    let denominator = rows.len();
    let mut out = Map::new();
    out.insert("expected_answerable".into(), json!(denominator));
    out.insert("measured".into(), json!(measured));
    if denominator > 0 {
        for (k, v) in counts {
            out.insert(k, json!((v as f64) / (denominator as f64)));
        }
        out.insert(
            "admitted_session_recall".into(),
            json!(admitted / (denominator as f64)),
        );
        out.insert(
            "admitted_recall_all".into(),
            json!((admitted_all as f64) / (denominator as f64)),
        );
    } else {
        out.insert("admitted_session_recall".into(), Value::Null);
        out.insert("admitted_recall_all".into(), Value::Null);
    }
    out.insert(
        "ndcg_note".into(),
        json!("Repository-standard nDCG is separate from upstream ndcg_any's discount variant."),
    );

    Ok(Value::Object(out))
}

pub fn summarize_external_jobs(jobs: &[Value]) -> (Value, Vec<Value>) {
    let mut grouped: BTreeMap<(String, String), Vec<&Value>> = BTreeMap::new();
    let mut failures: Vec<Value> = Vec::new();
    for job in jobs {
        grouped
            .entry((
                str_field(job, "dataset").to_string(),
                str_field(job, "mode").to_string(),
            ))
            .or_default()
            .push(job);
    }

    let mut output = Map::new();
    for ((dataset, mode), group) in &grouped {
        let answers: Vec<&Value> = group
            .iter()
            .flat_map(|j| j["answers"].as_array().into_iter().flatten())
            .collect();
        let current: Vec<&Value> = group
            .iter()
            .filter(|j| !has_truthy_field(j, "reused_baseline"))
            .flat_map(|j| j["answers"].as_array().into_iter().flatten())
            .collect();
        let completed: Vec<&Value> = answers
            .iter()
            .copied()
            .filter(|a| !is_pending_error(str_field(a, "error")))
            .collect();
        let current_completed: Vec<&Value> = current
            .iter()
            .copied()
            .filter(|a| !is_pending_error(str_field(a, "error")))
            .collect();
        let exec_errors = completed
            .iter()
            .filter(|a| {
                !str_field(a, "error").is_empty() || !str_field(a, "memory_write_error").is_empty()
            })
            .count();

        let correct_count = answers
            .iter()
            .filter(|a| external_answer_successful(a))
            .count();
        let unexecuted = answers
            .iter()
            .filter(|a| str_field(a, "error").starts_with("not executed"))
            .count();
        let interrupted = answers
            .iter()
            .filter(|a| {
                let err = str_field(a, "error");
                err == "attempt interrupted before completion"
                    || err.starts_with("execution interrupted before checkpoint")
            })
            .count();

        let mut rerank_statuses: BTreeMap<String, usize> = BTreeMap::new();
        for a in &completed {
            let st = str_field(&a["rerank"], "status");
            if !st.is_empty() {
                *rerank_statuses.entry(st.to_string()).or_insert(0) += 1;
            }
        }

        let current_read: Vec<f64> = current_completed
            .iter()
            .map(|a| f64_field(a, "read_millis"))
            .collect();
        let search_ms: Vec<f64> = completed
            .iter()
            .map(|a| f64_field(a, "search_millis"))
            .collect();

        let mut result = json!({
            "expected_tasks": group.len(),
            "expected_answers": answers.len(),
            "completed_cases": completed.len(),
            "judged": answers.iter().filter(|a| bool_field(a, "judged")).count(),
            "unexecuted_cases": unexecuted,
            "interrupted_cases": interrupted,
            "correct": correct_count,
            "execution_errors": exec_errors,
            "accuracy_over_expected": (correct_count as f64) / (answers.len().max(1) as f64),
            "reused_baseline_answers": answers.len() - current.len(),
            "reader_input_tokens": current.iter().map(|a| i64_field(&a["reader_usage"], "input_tokens")).sum::<i64>(),
            "reader_output_tokens": current.iter().map(|a| i64_field(&a["reader_usage"], "output_tokens")).sum::<i64>(),
            "judge_input_tokens": current.iter().map(|a| i64_field(&a["judge_usage"], "input_tokens")).sum::<i64>(),
            "judge_output_tokens": current.iter().map(|a| i64_field(&a["judge_usage"], "output_tokens")).sum::<i64>(),
            "reader_p95_millis": json_number_opt(percentile_95(&current_read)),
            "search_p95_millis_including_queue": json_number_opt(percentile_95(&search_ms)),
            "omitted_context_records": answers.iter().map(|a| i64_field(a, "omitted_context_records")).sum::<i64>(),
            "rerank_statuses": rerank_statuses,
        });

        if dataset.starts_with("formal_reasoning_") {
            let final_ok = group
                .iter()
                .filter(|j| {
                    j["answers"]
                        .as_array()
                        .and_then(|a| a.last())
                        .is_some_and(external_answer_successful)
                })
                .count();
            let all_ok = group
                .iter()
                .filter(|j| {
                    j["answers"]
                        .as_array()
                        .is_some_and(|a| a.iter().all(external_answer_successful))
                })
                .count();
            let macro_sum: f64 = group
                .iter()
                .map(|j| {
                    let ans = j["answers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    let ok = ans.iter().filter(|a| external_answer_successful(a)).count();
                    (ok as f64) / (ans.len().max(1) as f64)
                })
                .sum();
            let max_steps = group
                .iter()
                .map(|j| j["answers"].as_array().map(Vec::len).unwrap_or(0))
                .max()
                .unwrap_or(0);
            let mut per_step = Vec::with_capacity(max_steps);
            for i in 0..max_steps {
                let exp = group
                    .iter()
                    .filter(|j| j["answers"].as_array().is_some_and(|a| a.len() > i))
                    .count();
                let cor = group
                    .iter()
                    .filter(|j| {
                        j["answers"]
                            .as_array()
                            .and_then(|a| a.get(i))
                            .is_some_and(external_answer_successful)
                    })
                    .count();
                per_step.push(json!({ "step": i + 1, "expected": exp, "correct": cor }));
            }

            let obj = result.as_object_mut().unwrap();
            obj.insert("final_subtask_success".into(), json!(final_ok));
            obj.insert("all_subtasks_success".into(), json!(all_ok));
            obj.insert(
                "macro_progress".into(),
                json!(macro_sum / (group.len().max(1) as f64)),
            );
            obj.insert("per_step".into(), Value::Array(per_step));
        } else {
            let mut types: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
            for job in group {
                let key = if str_field(job, "id").ends_with("_abs") {
                    "abstention".to_string()
                } else {
                    str_field(job, "question_type").to_string()
                };
                if let Some(arr) = job["answers"].as_array() {
                    types.entry(key).or_default().extend(arr.iter());
                }
            }
            let mut by_type = Map::new();
            for (k, vals) in types {
                by_type.insert(
                    k,
                    json!({
                        "expected": vals.len(),
                        "correct": vals.iter().filter(|v| external_answer_successful(v)).count(),
                        "judged": vals.iter().filter(|v| bool_field(v, "judged")).count(),
                    }),
                );
            }
            result
                .as_object_mut()
                .unwrap()
                .insert("by_type".into(), Value::Object(by_type));
        }

        let ds_obj = output
            .entry(dataset.clone())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .unwrap();
        ds_obj.insert(mode.clone(), result);

        for job in group {
            if let Some(arr) = job["answers"].as_array() {
                for answer in arr {
                    if !external_answer_successful(answer) {
                        failures.push(json!({
                            "dataset": dataset,
                            "mode": mode,
                            "id": job["id"],
                            "step": answer["index"],
                            "question": answer["question"],
                            "reference": answer["reference"],
                            "answer": answer["answer"],
                            "error": answer.get("error").cloned().unwrap_or(Value::Null),
                            "raw_judge": answer["raw_judge"],
                            "context_sha256": answer["context_sha256"],
                        }));
                    }
                }
            }
        }
    }

    (Value::Object(output), failures)
}

fn collect_external_case_files(run: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(run)? {
        let path = entry?.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && (name.ends_with("-memory.json") || name.ends_with("-none.json"))
        {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

pub fn run_summarize_external(run_dir: &Path) -> Result<()> {
    let run = run_dir
        .canonicalize()
        .unwrap_or_else(|_| run_dir.to_path_buf());
    let manifest = read_json_file(&run.join("manifest.json"))?;
    let (expected, references) = external_expected_jobs(&manifest["plan"])?;

    let case_paths = collect_external_case_files(&run)?;
    let mut jobs = Vec::with_capacity(case_paths.len());
    let mut actual: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for path in &case_paths {
        let job = read_json_file(path)?;
        let key = (
            str_field(&job, "dataset").to_string(),
            str_field(&job, "id").to_string(),
            str_field(&job, "mode").to_string(),
        );
        let ans_len = job["answers"].as_array().map(Vec::len).unwrap_or(0);
        if actual.insert(key, ans_len).is_some() {
            bail!(
                "Expected case files missing, duplicated or changed; refusing a reduced denominator"
            );
        }
        jobs.push(job);
    }
    if actual != expected || actual.len() != jobs.len() {
        bail!("Expected case files missing, duplicated or changed; refusing a reduced denominator");
    }

    let (mut datasets, failures) = summarize_external_jobs(&jobs);
    if let Some(lm_mem) = datasets
        .get_mut("longmemeval_s")
        .and_then(|v| v.get_mut("memory"))
        .and_then(Value::as_object_mut)
    {
        lm_mem.insert(
            "official_session_retrieval".into(),
            external_official_sessions(&jobs, &references)?,
        );
    }

    let lookup: HashMap<(String, String, String), &Value> = jobs
        .iter()
        .map(|j| {
            (
                (
                    str_field(j, "dataset").to_string(),
                    str_field(j, "id").to_string(),
                    str_field(j, "mode").to_string(),
                ),
                j,
            )
        })
        .collect();

    let mut paired_counts: BTreeMap<String, BTreeMap<&'static str, usize>> = BTreeMap::new();
    for job in &jobs {
        if str_field(job, "mode") != "memory" {
            continue;
        }
        let ds = str_field(job, "dataset");
        let id = str_field(job, "id");
        let Some(&other) = lookup.get(&(ds.to_string(), id.to_string(), "none".to_string())) else {
            continue;
        };
        let counts = paired_counts.entry(ds.to_string()).or_default();
        let mem_ans = job["answers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let none_ans = other["answers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for (mem, none) in mem_ans.iter().zip(none_ans.iter()) {
            if is_pending_error(str_field(mem, "error"))
                || is_pending_error(str_field(none, "error"))
            {
                continue;
            }
            let m_ok = external_answer_successful(mem);
            let n_ok = external_answer_successful(none);
            *counts.entry("completed_pairs").or_insert(0) += 1;
            *counts.entry("memory_gains").or_insert(0) += usize::from(m_ok && !n_ok);
            *counts.entry("memory_regressions").or_insert(0) += usize::from(n_ok && !m_ok);
            let m_sha = str_field(mem, "context_sha256");
            if !m_sha.is_empty() && m_sha == str_field(none, "context_sha256") {
                *counts.entry("identical_context_pairs").or_insert(0) += 1;
                *counts
                    .entry("identical_context_grade_disagreements")
                    .or_insert(0) += usize::from(m_ok != n_ok);
            } else if ds.starts_with("formal_reasoning_") && !str_field(mem, "context").is_empty() {
                *counts.entry("with_history_pairs").or_insert(0) += 1;
                *counts.entry("with_history_gains").or_insert(0) += usize::from(m_ok && !n_ok);
                *counts.entry("with_history_regressions").or_insert(0) +=
                    usize::from(n_ok && !m_ok);
            }
        }
    }

    let mut paired_json = Map::new();
    for (ds, counts) in paired_counts {
        let mut cm = Map::new();
        for (k, v) in counts {
            cm.insert(k.to_string(), json!(v));
        }
        paired_json.insert(ds, Value::Object(cm));
    }

    let completion_path = run.join("completion.json");
    let completed = completion_path.exists()
        && !read_json_file(&completion_path)
            .ok()
            .and_then(|v| v.get("cancelled").and_then(Value::as_bool))
            .unwrap_or(true);

    let total_expected: usize = expected.values().sum();
    let report = json!({
        "scope": manifest["scope"],
        "expected_answers": total_expected,
        "datasets": datasets,
        "paired": Value::Object(paired_json),
        "pipeline_completed": completed,
        "interpretation": "Reference agreement, raw-memory retrieval and configured agent only; not worker ingestion, independent factual calibration or published baseline comparability."
    });

    let out = run.join("reports");
    create_private_dir(&out, true)?;
    write_private_json(&out.join("summary.json"), &report, false)?;
    write_private_json(&out.join("failures.json"), &Value::Array(failures), false)?;

    if let Some(ds_map) = report["datasets"].as_object() {
        for (dataset, modes) in ds_map {
            if let Some(m_map) = modes.as_object() {
                for (mode, res) in m_map {
                    println!(
                        "{dataset} {mode}: {}/{}, judged {}, errors {}",
                        i64_field(res, "correct"),
                        i64_field(res, "expected_answers"),
                        i64_field(res, "judged"),
                        i64_field(res, "execution_errors"),
                    );
                }
            }
        }
    }
    println!("Reports: {}", out.display());
    Ok(())
}

pub fn seal_external_run(run_dir: &Path, process_exit_code: i32) -> Result<usize> {
    let run = run_dir
        .canonicalize()
        .unwrap_or_else(|_| run_dir.to_path_buf());
    let target = run.join("sealed.json");
    if target.exists() {
        bail!("Journal is already sealed");
    }

    let manifest_raw = fs::read(run.join("manifest.json"))
        .with_context(|| format!("read {}", run.join("manifest.json").display()))?;
    let manifest: Value = serde_json::from_slice(&manifest_raw)?;
    let (expected, _) = external_expected_jobs(&manifest["plan"])?;

    let paths = collect_external_case_files(&run)?;
    let mut actual: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for path in paths {
        let raw = fs::read(&path)?;
        let job: Value = serde_json::from_slice(&raw)?;
        let key = (
            str_field(&job, "dataset").to_string(),
            str_field(&job, "id").to_string(),
            str_field(&job, "mode").to_string(),
        );
        let ans_len = job["answers"].as_array().map(Vec::len).unwrap_or(0);
        if actual.insert(key, ans_len).is_some() {
            bail!("Duplicate case in journal");
        }
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("invalid filename"))?
            .to_string();
        files.insert(filename, sha256_hex(&raw));
    }

    if actual != expected {
        bail!("Journal is missing expected cases or has changed denominators");
    }

    if process_exit_code == 0 {
        let completion = read_json_file(&run.join("completion.json"))?;
        let cancelled = completion
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let jobs = completion.get("jobs").and_then(Value::as_u64).unwrap_or(0) as usize;
        if cancelled || jobs != expected.len() {
            bail!("Successful process did not complete the declared matrix");
        }
    }

    let seal = json!({
        "protocol": "memstation.external.memory.v1",
        "manifest_sha256": sha256_hex(&manifest_raw),
        "files": files,
        "process_exit_code": process_exit_code,
        "process_finished_at": Utc::now().to_rfc3339(),
    });
    write_private_json(&target, &seal, true)?;
    Ok(files.len())
}

// ============================================================================
// 4. prepare-external
// ============================================================================

async fn download_atomic(client: &reqwest::Client, url: &str, path: &Path) -> Result<()> {
    if path.exists() {
        bail!("Refusing to overwrite {}", path.display());
    }
    let tmp_name = format!(
        "{}.download",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact")
    );
    let tmp = path.with_file_name(tmp_name);
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error fetching {url}"))?;
    let bytes = resp.bytes().await?;
    {
        let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        out.write_all(&bytes)?;
        out.flush()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn validate_prepare_external_args(args: &PrepareExternalArgs) -> Result<()> {
    if args.tracks != ExternalTracks::Longmemeval
        && args.arena_baseline_run.is_none()
        && !args.create_arena_baseline
    {
        bail!(
            "MemoryArena requires --arena-baseline-run; new controls require explicit --create-arena-baseline"
        );
    }
    if let Some(ref baseline) = args.arena_baseline_run
        && !baseline.join("completion.json").is_file()
    {
        bail!("Arena baseline must be a completed run");
    }
    if !(1..=30).contains(&args.per_group) || !(1..=8).contains(&args.concurrency) {
        bail!("per-group must be 1..30 and concurrency 1..8");
    }
    Ok(())
}

pub async fn prepare_external_run(args: &PrepareExternalArgs) -> Result<()> {
    validate_prepare_external_args(args)?;

    let out = if args.output.is_absolute() {
        args.output.clone()
    } else {
        std::env::current_dir()?.join(&args.output)
    };
    if out.exists() {
        bail!(
            "Refusing to overwrite existing output directory {}",
            out.display()
        );
    }
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    create_private_dir(&out, false)?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()?;

    let mut selected: Vec<String> = Vec::new();
    let mut longmem_path: Option<PathBuf> = None;

    if args.tracks != ExternalTracks::Memoryarena {
        let lm_path = match &args.longmemeval_path {
            Some(p) => p.canonicalize().unwrap_or_else(|_| p.clone()),
            None => {
                let target = out.join("longmemeval_s_cleaned.json");
                let url = format!(
                    "https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/{LONGMEM_REVISION}/longmemeval_s_cleaned.json"
                );
                download_atomic(&client, &url, &target).await?;
                target
            }
        };
        if file_sha256(&lm_path)? != LONGMEM_SHA256 {
            bail!("LongMemEval file differs from the pinned cleaned S release");
        }
        let rows = read_json_file(&lm_path)?;
        let arr = rows
            .as_array()
            .ok_or_else(|| anyhow!("LongMemEval JSON is not an array"))?;
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in arr {
            let qid = str_field(row, "question_id").to_string();
            let grp = if qid.ends_with("_abs") {
                "abstention".to_string()
            } else {
                str_field(row, "question_type").to_string()
            };
            groups.entry(grp).or_default().push(qid);
        }
        let expected_groups: BTreeSet<String> = [
            "abstention",
            "single-session-user",
            "single-session-assistant",
            "single-session-preference",
            "knowledge-update",
            "temporal-reasoning",
            "multi-session",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let actual_groups: BTreeSet<String> = groups.keys().cloned().collect();
        if actual_groups != expected_groups {
            bail!("Unexpected LongMemEval capability groups");
        }
        for (name, mut ids) in groups {
            ids.sort_by_cached_key(|v| sha256_hex(format!("{}:{v}", args.seed).as_bytes()));
            if args.all_questions {
                selected.extend(ids);
            } else {
                if ids.len() < args.per_group {
                    bail!("Insufficient questions in {name}");
                }
                selected.extend(ids.into_iter().take(args.per_group));
            }
        }
        longmem_path = Some(lm_path);
    }

    let mut arena = Vec::new();
    if args.tracks != ExternalTracks::Longmemeval {
        for name in ["formal_reasoning_math", "formal_reasoning_phys"] {
            let path = out.join(format!("{name}.jsonl"));
            let url = format!(
                "https://huggingface.co/datasets/ZexueHe/memoryarena/resolve/{ARENA_REVISION}/{name}/data.jsonl"
            );
            download_atomic(&client, &url, &path).await?;
            arena.push(json!({
                "name": name,
                "path": path.to_string_lossy(),
                "sha256": file_sha256(&path)?,
                "revision": ARENA_REVISION,
            }));
        }
    }

    let longmem_scope = if args.all_questions {
        "complete"
    } else {
        "stratified"
    };
    let longmem_val = match &longmem_path {
        Some(p) => json!({
            "path": p.to_string_lossy(),
            "sha256": LONGMEM_SHA256,
            "revision": LONGMEM_REVISION,
            "question_ids": selected,
        }),
        None => Value::Null,
    };

    let mut plan = json!({
        "scope": format!("{}: {longmem_scope} LongMemEval-S when selected; complete MemoryArena math/physics when selected; paired raw-memory and no-memory controls", args.tracks.as_str()),
        "longmemeval": longmem_val,
        "arena": arena,
        "top_n": 10,
        "context_bytes": 64000,
        "longmem_max_output_tokens": 4096,
        "arena_max_output_tokens": 8192,
        "concurrency": args.concurrency,
        "rerank_timeout_seconds": 180,
        "source_policy": "original_full_sessions_and_own_past_question_solution_only",
        "arena_agent": "single_call_no_external_tools",
        "judge_signal_in_memory": false,
        "reader_policy": "interpretation",
        "granularity": "session",
        "rerank_max_candidates": 50,
        "rerank_candidate_multiplier": 6,
        "context_order": "relevance",
    });

    if !arena.is_empty() {
        let obj = plan.as_object_mut().unwrap();
        obj.insert(
            "create_arena_baseline".into(),
            json!(args.create_arena_baseline),
        );
        if let Some(ref baseline_dir) = args.arena_baseline_run {
            let root = baseline_dir
                .canonicalize()
                .unwrap_or_else(|_| baseline_dir.clone());
            let manifest_path = root.join("manifest.json");
            obj.insert(
                "arena_baseline_manifest".into(),
                json!({
                    "path": manifest_path.to_string_lossy(),
                    "sha256": file_sha256(&manifest_path)?,
                }),
            );
            let mut baselines = Map::new();
            let mut none_files: Vec<PathBuf> = fs::read_dir(&root)?
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with("-none.json"))
                })
                .collect();
            none_files.sort();
            for p in none_files {
                let row = read_json_file(&p)?;
                let id = str_field(&row, "id").to_string();
                baselines.insert(
                    id,
                    json!({
                        "path": p.to_string_lossy(),
                        "sha256": file_sha256(&p)?,
                    }),
                );
            }
            obj.insert("arena_baselines".into(), Value::Object(baselines));
            obj.insert(
                "arena_baseline_policy".into(),
                json!("Historical complete low model-only controls retained verbatim; no reader/judge calls; original budgets retained; not a same-budget causal ablation"),
            );
        }
    }

    let selection_json = json!({
        "seed": args.seed,
        "per_group": if args.all_questions { json!("all") } else { json!(args.per_group) },
        "ids": selected,
    });
    write_private_json(&out.join("plan.json"), &plan, false)?;
    write_private_json(&out.join("selection.json"), &selection_json, false)?;

    println!(
        "Prepared {} LongMemEval questions and {} complete formal-reasoning tracks: {}",
        selected.len(),
        arena.len(),
        out.join("plan.json").display()
    );
    Ok(())
}

// ============================================================================
// 5. prepare-regression
// ============================================================================

fn stable_sort_by_id<'a>(items: &[&'a Value], seed: &str) -> Vec<&'a Value> {
    let mut out = items.to_vec();
    out.sort_by_cached_key(|v| sha256_hex(format!("{seed}:{}", str_field(v, "id")).as_bytes()));
    out
}

fn select_arena_chains(jobs: &[Value], seed: &str) -> Result<Vec<Value>> {
    let mut selected = Vec::new();
    for domain in ["formal_reasoning_math", "formal_reasoning_phys"] {
        let rows: Vec<&Value> = jobs
            .iter()
            .filter(|j| str_field(j, "dataset") == domain)
            .collect();
        for kind in ["execution_failure", "wrong_answer", "success_control"] {
            let candidates: Vec<&Value> = rows
                .iter()
                .copied()
                .filter(|j| {
                    let ans = j["answers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    match kind {
                        "execution_failure" => {
                            ans.iter().any(|x| !str_field(x, "error").is_empty())
                        }
                        "wrong_answer" => {
                            ans.iter().all(|x| str_field(x, "error").is_empty())
                                && ans.iter().any(|x| !bool_field(x, "correct"))
                        }
                        "success_control" => ans.iter().all(|x| {
                            bool_field(x, "judged")
                                && bool_field(x, "correct")
                                && str_field(x, "error").is_empty()
                        }),
                        _ => false,
                    }
                })
                .collect();
            if candidates.is_empty() {
                bail!("No {kind} chain for {domain}");
            }
            let min_steps = candidates
                .iter()
                .map(|r| r["answers"].as_array().map(Vec::len).unwrap_or(0))
                .min()
                .unwrap_or(0);
            let shortest: Vec<&Value> = candidates
                .into_iter()
                .filter(|r| r["answers"].as_array().map(Vec::len).unwrap_or(0) == min_steps)
                .collect();
            let chosen = stable_sort_by_id(&shortest, seed)[0];
            let id = str_field(chosen, "id");
            let task_id: i64 = id
                .rsplit_once('-')
                .and_then(|(_, rhs)| rhs.parse::<i64>().ok())
                .ok_or_else(|| anyhow!("cannot parse arena task_id from {id}"))?;
            selected.push(json!({
                "dataset": domain,
                "id": id,
                "task_id": task_id,
                "steps": min_steps,
                "prior_status": kind,
            }));
        }
    }
    Ok(selected)
}

pub fn prepare_regression_run(args: &PrepareRegressionArgs) -> Result<()> {
    let out = if args.output.is_absolute() {
        args.output.clone()
    } else {
        std::env::current_dir()?.join(&args.output)
    };
    if out.exists() {
        bail!("Use a fresh output directory");
    }

    let mut sources = Vec::new();
    let mut locomo: Vec<Value> = Vec::new();
    let mut seen_locomo: HashSet<String> = HashSet::new();

    for path in &args.locomo_results {
        let abs = path.canonicalize().unwrap_or_else(|_| path.clone());
        sources.push(json!({
            "path": abs.to_string_lossy(),
            "sha256": file_sha256(&abs)?,
        }));
        let parsed = read_json_file(&abs)?;
        for row in parsed["results"]
            .as_array()
            .ok_or_else(|| anyhow!("missing results in {}", abs.display()))?
        {
            let answer = &row["answer"];
            let qid = str_field(answer, "question_id").to_string();
            if !seen_locomo.insert(qid.clone()) {
                bail!("Repeated LOCOMO case: {qid}");
            }
            let prior_status = if !str_field(answer, "error").is_empty() {
                "execution_failure"
            } else if bool_field(answer, "correct") {
                "success_control"
            } else {
                "wrong_answer"
            };
            locomo.push(json!({
                "id": qid,
                "sample_id": answer["sample_id"],
                "category": answer["category"],
                "prior_status": prior_status,
            }));
        }
    }

    let mut selected_locomo: Vec<Value> = Vec::new();
    for category in 1..=4i64 {
        let failed: Vec<&Value> = locomo
            .iter()
            .filter(|r| {
                i64_field(r, "category") == category
                    && str_field(r, "prior_status") != "success_control"
            })
            .collect();
        if let Some(&first) = stable_sort_by_id(&failed, &args.seed).first() {
            selected_locomo.push(first.clone());
        }
    }
    let chosen_ids: HashSet<String> = selected_locomo
        .iter()
        .map(|r| str_field(r, "id").to_string())
        .collect();
    let remaining_failed: Vec<&Value> = locomo
        .iter()
        .filter(|r| {
            str_field(r, "prior_status") != "success_control"
                && !chosen_ids.contains(str_field(r, "id"))
        })
        .collect();
    let need_more_failures = 8usize.saturating_sub(selected_locomo.len());
    for item in stable_sort_by_id(&remaining_failed, &args.seed)
        .into_iter()
        .take(need_more_failures)
    {
        selected_locomo.push(item.clone());
    }
    let controls: Vec<&Value> = locomo
        .iter()
        .filter(|r| str_field(r, "prior_status") == "success_control")
        .collect();
    for item in stable_sort_by_id(&controls, &args.seed).into_iter().take(2) {
        selected_locomo.push(item.clone());
    }
    if selected_locomo.len() != 10 {
        bail!("Need eight LOCOMO failures across four categories and two controls");
    }
    selected_locomo.sort_by(|a, b| str_field(a, "id").cmp(str_field(b, "id")));

    let mut longmem_jobs = Vec::new();
    for entry in fs::read_dir(&args.longmem_run)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("-memory.json"))
        {
            let job = read_json_file(&path)?;
            if str_field(&job, "dataset") == "longmemeval_s" {
                longmem_jobs.push(job);
            }
        }
    }
    let mut long_selected: Vec<Value> = Vec::new();
    for job in &longmem_jobs {
        if let Some(a0) = job["answers"].as_array().and_then(|a| a.first())
            && !bool_field(a0, "correct")
        {
            let status = if !str_field(a0, "error").is_empty() {
                "execution_failure"
            } else {
                "wrong_answer"
            };
            long_selected.push(json!({
                "id": job["id"],
                "prior_status": status,
            }));
        }
    }
    for abstention in [true, false] {
        let candidates: Vec<Value> = longmem_jobs
            .iter()
            .filter(|j| {
                j["answers"]
                    .as_array()
                    .and_then(|a| a.first())
                    .is_some_and(|a0| bool_field(a0, "correct"))
                    && str_field(j, "id").ends_with("_abs") == abstention
            })
            .map(|j| json!({ "id": j["id"], "prior_status": "success_control" }))
            .collect();
        let refs: Vec<&Value> = candidates.iter().collect();
        if let Some(&first) = stable_sort_by_id(&refs, &args.seed).first() {
            long_selected.push(first.clone());
        }
    }
    long_selected.sort_by(|a, b| str_field(a, "id").cmp(str_field(b, "id")));

    let mut arena_jobs = Vec::new();
    for entry in fs::read_dir(&args.arena_run)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("-memory.json"))
        {
            arena_jobs.push(read_json_file(&path)?);
        }
    }
    let arena = select_arena_chains(&arena_jobs, &args.seed)?;

    let longmem_manifest_path = args
        .longmem_run
        .join("manifest.json")
        .canonicalize()
        .unwrap_or_else(|_| args.longmem_run.join("manifest.json"));
    let arena_manifest_path = args
        .arena_run
        .join("manifest.json")
        .canonicalize()
        .unwrap_or_else(|_| args.arena_run.join("manifest.json"));
    let manifest = read_json_file(&longmem_manifest_path)?;
    let arena_manifest = read_json_file(&arena_manifest_path)?;

    for p in [&longmem_manifest_path, &arena_manifest_path] {
        sources.push(json!({
            "path": p.to_string_lossy(),
            "sha256": file_sha256(p)?,
        }));
    }

    let mut arena_baselines = Map::new();
    for row in &arena {
        let id = str_field(row, "id");
        let p = args
            .arena_run
            .join(format!("{id}-none.json"))
            .canonicalize()
            .unwrap_or_else(|_| args.arena_run.join(format!("{id}-none.json")));
        arena_baselines.insert(
            id.to_string(),
            json!({
                "path": p.to_string_lossy(),
                "sha256": file_sha256(&p)?,
            }),
        );
    }

    let arena_steps: usize = arena
        .iter()
        .map(|r| r["steps"].as_u64().unwrap_or(0) as usize)
        .sum();
    let expected_questions = selected_locomo.len() + long_selected.len() + arena_steps;
    let modes = ["none", "raw", "derived", "combined"];
    let expected_answers = expected_questions * modes.len();

    let locomo_dataset_abs = args
        .locomo_dataset
        .canonicalize()
        .unwrap_or_else(|_| args.locomo_dataset.clone());

    let plan = json!({
        "version": 1,
        "scope": "Failure-enriched development regression; all five prior LongMemEval failures, controls, and six complete shortest Arena chains; not representative or held out",
        "seed": args.seed,
        "locomo": {
            "path": locomo_dataset_abs.to_string_lossy(),
            "sha256": file_sha256(&locomo_dataset_abs)?,
        },
        "longmemeval": manifest["plan"]["longmemeval"],
        "arena": arena_manifest["plan"]["arena"],
        "selection": {
            "locomo": selected_locomo,
            "longmemeval": long_selected,
            "arena": arena,
        },
        "selection_sources": sources,
        "arena_baseline_manifest": {
            "path": arena_manifest_path.to_string_lossy(),
            "sha256": file_sha256(&arena_manifest_path)?,
        },
        "arena_baselines": Value::Object(arena_baselines),
        "arena_baseline_policy": "Reuse historical complete low model-only controls, including failures; no reader/judge calls; original budget retained, not same-budget causal comparison",
        "modes": modes,
        "reader_output_tokens": 16384,
        "max_output_tokens": 65536,
        "context_bytes": 128000,
        "top_n": 10,
        "rerank_candidates": 50,
        "reader_thinking": {
            "locomo": "high",
            "longmemeval_s": "high",
            "formal_reasoning_math": "low",
            "formal_reasoning_phys": "low",
        },
        "worker_thinking": "low",
        "concurrency": 4,
        "source_policy": "all original histories; chronological own past complete solutions only; no references, grades, query-directed extraction or future background",
        "expected_questions": expected_questions,
        "expected_answers": expected_answers,
    });

    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    create_private_dir(&out, false)?;
    let plan_path = out.join("plan.json");
    write_private_json(&plan_path, &plan, false)?;
    println!(
        "Frozen {expected_questions} questions / {expected_answers} answers: {}",
        plan_path.display()
    );
    Ok(())
}

// ============================================================================
// 6. integration two-groups
// ============================================================================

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

// ============================================================================
// Ported Unit Tests (from test_memory_profile.py, test_memory_regression.py,
// and test_memory_external_summary.py)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_row(variant: &str, correct: bool, error: &str) -> Value {
        json!({
            "dataset": "locomo",
            "question_id": "q",
            "variant": variant,
            "mode": "combined",
            "qa": true,
            "answer": {
                "correct": correct,
                "judged": error.is_empty(),
                "error": error,
                "search_millis": 1,
                "read_millis": 1,
                "rerank": {},
                "context": "same",
                "context_sha256": "same"
            }
        })
    }

    fn regression_row(
        group: &str,
        index: i64,
        correct: bool,
        error: &str,
        write_error: &str,
    ) -> Value {
        json!({
            "dataset": "formal_reasoning_math",
            "mode": "combined",
            "group": group,
            "prior_status": "wrong_answer",
            "answer": {
                "index": index,
                "correct": correct,
                "judged": error.is_empty(),
                "error": error,
                "memory_write_error": write_error,
                "read_millis": 1,
                "search_millis": 1,
                "omitted_context_records": 0,
                "rerank": {},
                "reader_usage": { "input_tokens": 1, "output_tokens": 2, "total_tokens": 3 },
                "judge_usage": { "input_tokens": 1, "output_tokens": 1, "total_tokens": 2 }
            }
        })
    }

    fn external_answer(correct: bool, error: &str) -> Value {
        json!({
            "correct": correct,
            "judged": error.is_empty(),
            "error": error,
            "reader_usage": { "input_tokens": 1, "output_tokens": 1 },
            "judge_usage": { "input_tokens": 1, "output_tokens": 1 },
            "read_millis": 1,
            "search_millis": 0,
            "omitted_context_records": 0,
            "rerank": { "status": "" },
            "index": 0,
            "question": "synthetic",
            "reference": "synthetic",
            "answer": "synthetic",
            "raw_judge": "",
            "context_sha256": "synthetic"
        })
    }

    // --- Ported from test_memory_profile.py ---

    #[test]
    fn profile_execution_failure_stays_in_quality_denominator() {
        let rows = vec![
            profile_row("4b-50", true, ""),
            profile_row("4b-20", false, "reader: exhausted budget"),
        ];
        let (metrics, pairs) = summarize_profile_rows(&rows);
        let failed = &metrics["locomo"]["4b-20"]["combined"];
        assert_eq!(failed["expected_qa"], 1);
        assert_eq!(failed["accuracy"], 0.0);
        assert_eq!(failed["execution_errors"], 1);
        assert_eq!(pairs["locomo"]["4b-20:combined"]["regressions"], 1);
    }

    #[test]
    fn profile_arena_does_not_enter_static_profile() {
        let plan = json!({
            "selection": {
                "locomo": [{ "id": "q", "sample_id": "c" }],
                "longmemeval": [],
                "arena": [{ "id": "arena", "steps": 10 }]
            }
        });
        let profile = json!({
            "variants": [{ "name": "4b-50" }],
            "modes": ["raw", "derived", "combined"]
        });
        let cases = profile_expected_cases(&plan, &profile).unwrap();
        assert_eq!(cases.len(), 3);
        assert!(cases.values().all(|v| v.0 == "locomo"));
    }

    // --- Ported from test_memory_regression.py ---

    #[test]
    fn regression_complete_chain_denominators_are_fixed() {
        let mut plan = json!({
            "selection": {
                "locomo": [{ "id": "c.1", "sample_id": "c" }],
                "longmemeval": [{ "id": "q" }],
                "arena": [{ "id": "formal_reasoning_math-2", "dataset": "formal_reasoning_math", "steps": 2 }]
            },
            "modes": ["none", "raw", "derived", "combined"],
            "expected_answers": 16
        });
        let expected = regression_expected_cases(&plan).unwrap();
        assert_eq!(expected.len(), 16);
        assert_eq!(
            expected
                .values()
                .filter(|v| v.0 == "formal_reasoning_math")
                .count(),
            8
        );
        plan["expected_answers"] = json!(12);
        assert!(regression_expected_cases(&plan).is_err());
    }

    #[test]
    fn regression_macro_progress_and_final_success_are_not_micro_accuracy() {
        let rows = vec![
            regression_row("a", 0, true, "", ""),
            regression_row("a", 1, true, "", ""),
            regression_row("a", 2, true, "", ""),
            regression_row("b", 0, false, "reader: budget exhausted", ""),
        ];
        let result = &summarize_regression_rows(&rows)["formal_reasoning_math"]["combined"];
        assert!((result["accuracy"].as_f64().unwrap() - 0.75).abs() < 1e-12);
        assert!((result["macro_progress"].as_f64().unwrap() - 0.5).abs() < 1e-12);
        assert_eq!(result["final_subtask_success"], 1);
        assert_eq!(result["execution_errors"], 1);
        assert_eq!(result["expected"], 4);
    }

    #[test]
    fn regression_reused_baseline_usage_is_not_current_spending() {
        let mut reused = regression_row("a", 0, false, "reader: output budget exhausted", "");
        reused["mode"] = json!("none");
        reused["reused_baseline"] = json!({ "result": { "sha256": "pinned" } });
        let result = &summarize_regression_rows(&[reused])["formal_reasoning_math"]["none"];
        assert_eq!(result["reused_baseline_answers"], 1);
        assert_eq!(result["reader_tokens"]["total_tokens"], 0);
        assert_eq!(result["judge_tokens"]["total_tokens"], 0);
        assert_eq!(result["execution_errors"], 1);
        assert_eq!(result["expected"], 1);
    }

    #[test]
    fn regression_write_failure_is_distinct_from_answer_correctness() {
        let rows = vec![
            regression_row("a", 0, true, "", "failed commit"),
            regression_row("b", 0, false, "not executed", ""),
        ];
        let result = &summarize_regression_rows(&rows)["formal_reasoning_math"]["combined"];
        assert_eq!(result["correct"], 0);
        assert_eq!(result["qa_correct_before_memory_write"], 1);
        assert_eq!(result["memory_write_errors"], 1);
        assert_eq!(result["completed"], 1);
        assert_eq!(result["expected"], 2);
    }

    // --- Ported from test_memory_external_summary.py ---

    #[test]
    fn external_reused_model_control_does_not_spend_current_tokens() {
        let job = json!({
            "dataset": "formal_reasoning_math",
            "id": "old",
            "mode": "none",
            "answers": [external_answer(false, "reader: budget exhausted")],
            "reused_baseline": { "result": { "sha256": "pinned" } }
        });
        let (output, failures) = summarize_external_jobs(&[job]);
        let result = &output["formal_reasoning_math"]["none"];
        assert_eq!(result["reused_baseline_answers"], 1);
        assert_eq!(result["reader_input_tokens"], 0);
        assert_eq!(result["judge_input_tokens"], 0);
        assert!(result["reader_p95_millis"].is_null());
        assert_eq!(result["execution_errors"], 1);
        assert_eq!(failures.len(), 1);
    }

    #[tokio::test]
    async fn external_prepare_requires_explicit_control_policy_before_downloading() {
        let dir = std::env::temp_dir().join(format!("memstation-eval-prep-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("new");
        let args = PrepareExternalArgs {
            output: out.clone(),
            tracks: ExternalTracks::Memoryarena,
            longmemeval_path: None,
            per_group: 6,
            all_questions: false,
            seed: "memstation-external-2026-10-27".into(),
            concurrency: 4,
            arena_baseline_run: None,
            create_arena_baseline: false,
        };
        let err = prepare_external_run(&args).await.unwrap_err();
        assert!(
            err.to_string().contains("--arena-baseline-run"),
            "unexpected error: {err}"
        );
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_seal_keeps_all_cases_and_refuses_resealing() {
        let root = std::env::temp_dir().join(format!("memstation-eval-seal-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let data = root.join("source.json");
        fs::write(
            &data,
            serde_json::to_vec(&json!([{ "question_id": "fixture" }])).unwrap(),
        )
        .unwrap();
        let plan = json!({
            "longmemeval": {
                "path": data.to_string_lossy(),
                "sha256": file_sha256(&data).unwrap(),
                "question_ids": ["fixture"]
            },
            "arena": []
        });
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&json!({ "plan": plan })).unwrap(),
        )
        .unwrap();
        for mode in ["memory", "none"] {
            let job = json!({
                "dataset": "longmemeval_s",
                "id": "fixture",
                "mode": mode,
                "answers": [external_answer(false, "not executed")]
            });
            fs::write(
                root.join(format!("fixture-{mode}.json")),
                serde_json::to_vec(&job).unwrap(),
            )
            .unwrap();
        }

        let sealed_count = seal_external_run(&root, 2).unwrap();
        assert_eq!(sealed_count, 2);
        let seal = read_json_file(&root.join("sealed.json")).unwrap();
        assert_eq!(seal["files"].as_object().unwrap().len(), 2);
        assert_eq!(seal["process_exit_code"], 2);

        // Refuses re-sealing an already sealed journal.
        assert!(seal_external_run(&root, 2).is_err());

        // Removing a case file and re-attempting seal must fail closed.
        fs::remove_file(root.join("fixture-none.json")).unwrap();
        fs::remove_file(root.join("sealed.json")).unwrap();
        assert!(seal_external_run(&root, 2).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn external_arena_only_plan_retains_both_complete_conditions() {
        let dir = std::env::temp_dir().join(format!("memstation-eval-arena-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let data = dir.join("arena.jsonl");
        fs::write(
            &data,
            format!("{}\n", json!({ "id": 3, "questions": ["a", "b"] })),
        )
        .unwrap();
        let plan = json!({
            "arena": [{
                "name": "formal_reasoning_math",
                "path": data.to_string_lossy(),
                "sha256": file_sha256(&data).unwrap()
            }]
        });
        let (expected, references) = external_expected_jobs(&plan).unwrap();
        assert!(references.is_empty());
        assert_eq!(expected.values().sum::<usize>(), 4);
        let modes: HashSet<String> = expected.keys().map(|k| k.2.clone()).collect();
        assert_eq!(modes, HashSet::from(["memory".into(), "none".into()]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_macro_micro_final_and_error_denominators_differ() {
        let jobs = vec![
            json!({
                "dataset": "formal_reasoning_math",
                "id": "one",
                "mode": "memory",
                "answers": [external_answer(true, ""), external_answer(true, "")]
            }),
            json!({
                "dataset": "formal_reasoning_math",
                "id": "two",
                "mode": "memory",
                "answers": [
                    external_answer(true, ""),
                    external_answer(false, ""),
                    external_answer(false, "reader: budget exhausted")
                ]
            }),
        ];
        let (output, failures) = summarize_external_jobs(&jobs);
        let result = &output["formal_reasoning_math"]["memory"];
        assert_eq!(result["expected_answers"], 5);
        assert_eq!(result["judged"], 4);
        assert_eq!(result["execution_errors"], 1);
        assert!((result["accuracy_over_expected"].as_f64().unwrap() - 0.6).abs() < 1e-12);
        assert!(
            (result["macro_progress"].as_f64().unwrap() - (1.0 + 1.0 / 3.0) / 2.0).abs() < 1e-12
        );
        assert_eq!(result["final_subtask_success"], 1);
        assert_eq!(result["all_subtasks_success"], 1);
        assert_eq!(failures.len(), 2);
    }

    #[test]
    fn external_official_session_recall_deduplicates_source_identity() {
        let mut references = HashMap::new();
        references.insert(
            "q".to_string(),
            json!({
                "answer_session_ids": ["A", "B"],
                "haystack_session_ids": ["A", "A", "B"]
            }),
        );
        let mut jobs = vec![json!({
            "dataset": "longmemeval_s",
            "mode": "memory",
            "id": "q",
            "answers": [{
                "search": {
                    "results": [
                        { "document": { "id": "record-001" } },
                        { "document": { "id": "record-002" } },
                        { "document": { "id": "record-003" } }
                    ]
                },
                "source_ids": ["record-002", "record-003"]
            }]
        })];

        let metrics = external_official_sessions(&jobs, &references).unwrap();
        assert_eq!(metrics["recall_any_at_1"], 1.0);
        assert_eq!(metrics["recall_all_at_1"], 0.0);
        assert_eq!(metrics["recall_all_at_3"], 1.0);
        assert_eq!(metrics["admitted_session_recall"], 1.0);
        assert_eq!(metrics["admitted_recall_all"], 1.0);

        jobs[0]["answers"][0]["source_ids"] = json!(["record-000"]);
        assert!(external_official_sessions(&jobs, &references).is_err());
    }
}
