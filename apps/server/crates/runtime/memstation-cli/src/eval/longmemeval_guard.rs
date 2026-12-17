//! Offline only. No control result, question group or evidence label reaches retrieval.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{sha256_hex, write_private_json};
use crate::eval_runner::{binomial_upper_tail, exact_mcnemar_p};

#[derive(Debug, Clone, clap::Args)]
pub struct PlanArgs {
    #[arg(long)]
    plan: PathBuf,
    #[arg(long)]
    plan_sha256: String,
    /// Create a new result file. Existing results are never overwritten.
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug, Clone, clap::Args)]
pub struct GuardArgs {
    #[command(flatten)]
    files: PlanArgs,
    #[arg(long)]
    report: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    protocol_sha256: String,
    max_calls: u64,
    max_tokens: u64,
    controls: Vec<Control>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    protocol_sha256: String,
    rows: Vec<Row>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Correct,
    Wrong,
    Error,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    id: String,
    group: String,
    // Defined by the frozen reference ranking, never by the candidate's hits.
    tail: bool,
    prompt_sha256: String,
    anchor_prompt_sha256: String,
    current_prompt_sha256: String,
    // The complete annotation set is independent of retrieval depth and all runs.
    #[serde(deserialize_with = "evidence_ids")]
    required: BTreeSet<String>,
    anchor: Outcome,
    anchor_repeat: Outcome,
    current: Outcome,
    current_repeat: Outcome,
    // Union of marked messages visible in either control on each surface.
    #[serde(deserialize_with = "evidence_ids")]
    main: BTreeSet<String>,
    #[serde(deserialize_with = "evidence_ids")]
    gateway: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    prompt_sha256: String,
    outcome: Outcome,
    calls: u64,
    tokens: u64,
    #[serde(deserialize_with = "evidence_ids")]
    main: BTreeSet<String>,
    #[serde(deserialize_with = "evidence_ids")]
    gateway: BTreeSet<String>,
}

#[derive(Default, Serialize)]
struct Pair {
    gains: usize,
    losses: usize,
}

impl Pair {
    fn record(&mut self, before: Outcome, after: Outcome) {
        self.gains += usize::from(before != Outcome::Correct && after == Outcome::Correct);
        self.losses += usize::from(before == Outcome::Correct && after != Outcome::Correct);
    }
}

#[derive(Default, Serialize)]
struct Comparison {
    correct: usize,
    repeat: Pair,
    candidate: Pair,
}

impl Comparison {
    fn record(&mut self, base: Outcome, repeat: Outcome, candidate: Outcome) {
        self.correct += usize::from(base == Outcome::Correct);
        self.repeat.record(base, repeat);
        self.candidate.record(base, candidate);
    }

    fn check(&self, name: &str, reasons: &mut Vec<String>) -> Value {
        let Pair { gains, losses } = self.candidate;
        let p = exact_mcnemar_p(gains, losses);
        let noise = self.repeat.gains.abs_diff(self.repeat.losses);
        // Match the LOCOMO guard's one-observation floor for zero repeat losses.
        let rate = self.repeat.losses.max(1) as f64 / self.correct.max(1) as f64;
        let excess = binomial_upper_tail(self.correct, losses, rate);
        if losses > gains || excess < 0.05 {
            reasons.push(format!("{name}: regression"));
        }
        if gains <= losses + noise || p >= 0.05 {
            reasons.push(format!("{name}: improvement not established"));
        }
        json!({"counts":self, "mcnemar_p":p, "excess_loss_p":excess})
    }
}

#[derive(Default, Serialize)]
struct Group {
    n: usize,
    anchor: usize,
    current: usize,
    candidate: usize,
    vs_anchor: Pair,
    vs_current: Pair,
}

impl Group {
    fn record(&mut self, control: &Control, outcome: Outcome) {
        self.n += 1;
        self.anchor += usize::from(control.anchor == Outcome::Correct);
        self.current += usize::from(control.current == Outcome::Correct);
        self.candidate += usize::from(outcome == Outcome::Correct);
        self.vs_anchor.record(control.anchor, outcome);
        self.vs_current.record(control.current, outcome);
    }

    fn check(&self, name: &str, reasons: &mut Vec<String>) {
        if self.candidate < self.anchor.max(self.current) {
            reasons.push(format!("{name}: accuracy dropped"));
        }
    }
}

fn evidence_ids<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeSet<String>, D::Error> {
    let mut ids = BTreeSet::new();
    for id in Vec::<String>::deserialize(d)? {
        if id.is_empty() || id.trim() != id || !ids.insert(id) {
            return Err(serde::de::Error::custom("invalid or duplicate evidence ID"));
        }
    }
    Ok(ids)
}

// Completeness is measured against all labeled positions, including positions
// missed by every arm. The control union only measures regressions.
#[derive(Default, Serialize)]
struct Answers {
    correct: usize,
    wrong: usize,
    errors: usize,
    persistent_misses: Vec<String>,
}

#[derive(Default, Serialize)]
struct Coverage {
    unmarked: Answers,
    missing: Answers,
    partial: Answers,
    complete: Answers,
}

impl Coverage {
    fn record(&mut self, required: usize, seen: usize, row: &Row, persistent: bool) {
        let bucket = if required == 0 {
            &mut self.unmarked
        } else if seen == 0 {
            &mut self.missing
        } else if seen < required {
            &mut self.partial
        } else {
            &mut self.complete
        };
        match row.outcome {
            Outcome::Correct => bucket.correct += 1,
            Outcome::Wrong => bucket.wrong += 1,
            Outcome::Error => bucket.errors += 1,
        }
        if persistent {
            bucket.persistent_misses.push(row.id.clone());
        }
    }
}

#[derive(Default, Serialize)]
struct PromptGroup {
    n: usize,
    #[serde(flatten)]
    comparison: Comparison,
}

#[derive(Default, Serialize)]
struct PromptSplit {
    unchanged: PromptGroup,
    changed: PromptGroup,
}

impl PromptSplit {
    fn record(&mut self, input: &str, outcome: Outcome, repeat: Outcome, row: &Row) {
        let group = if input == row.prompt_sha256 {
            &mut self.unchanged
        } else {
            &mut self.changed
        };
        group.n += 1;
        group.comparison.record(outcome, repeat, row.outcome);
    }
}

#[derive(Default, Serialize)]
struct Diagnostics {
    main: Coverage,
    gateway: Coverage,
    vs_anchor: PromptSplit,
    vs_current: PromptSplit,
}

impl Diagnostics {
    fn record(&mut self, c: &Control, r: &Row, persistent: bool) {
        let n = c.required.len();
        self.main.record(n, r.main.len(), r, persistent);
        self.gateway.record(n, r.gateway.len(), r, persistent);
        self.vs_anchor
            .record(&c.anchor_prompt_sha256, c.anchor, c.anchor_repeat, r);
        self.vs_current
            .record(&c.current_prompt_sha256, c.current, c.current_repeat, r);
    }
}

const GROUPS: [&str; 7] = [
    "abstention",
    "knowledge-update",
    "multi-session",
    "single-session-assistant",
    "single-session-preference",
    "single-session-user",
    "temporal-reasoning",
];

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn validate_plan(plan: &Plan) -> Result<()> {
    let n = plan.controls.len();
    ensure!(n >= 200, "incomplete cohort");
    ensure!(
        is_digest(&plan.protocol_sha256),
        "invalid protocol fingerprint"
    );
    let mut ids = BTreeSet::new();
    let mut sizes = BTreeMap::new();
    for c in &plan.controls {
        ensure!(
            is_digest(&c.id) && ids.insert(&c.id),
            "invalid or duplicate case"
        );
        ensure!(
            is_digest(&c.prompt_sha256)
                && is_digest(&c.current_prompt_sha256)
                && is_digest(&c.anchor_prompt_sha256),
            "invalid prompt digest for {}",
            c.id
        );
        ensure!(GROUPS.contains(&c.group.as_str()), "unknown group");
        *sizes.entry(&c.group).or_insert(0usize) += 1;
        ensure!(
            !c.tail || c.group != "abstention",
            "abstention has no marked evidence"
        );
        ensure!(
            c.required.is_empty() == (c.group == "abstention")
                && c.main.is_subset(&c.required)
                && c.gateway.is_subset(&c.required),
            "invalid control evidence labels for {}",
            c.id
        );
    }
    ensure!(
        sizes.len() == GROUPS.len() && sizes.values().all(|count| count * GROUPS.len() == n),
        "expected seven balanced groups"
    );
    Ok(())
}

// A bound on flips the edit itself could explain if unchanged prompts
// reproduce their original outcomes. Never feed these counts to a reader.
fn preflight(plan: &Plan) -> Result<Value> {
    validate_plan(plan)?;
    let errors = plan
        .controls
        .iter()
        .filter(|c| {
            [c.anchor, c.anchor_repeat, c.current, c.current_repeat].contains(&Outcome::Error)
        })
        .count();
    let bound = |control: fn(&Control) -> (&str, Outcome, Outcome)| {
        let (mut changed, mut changed_wrong, mut unchanged_wrong) = (0usize, 0usize, 0usize);
        let mut repeat = Pair::default();
        for c in &plan.controls {
            let (input, original, rerun) = control(c);
            repeat.record(original, rerun);
            if c.prompt_sha256 != input {
                changed += 1;
                changed_wrong += usize::from(original == Outcome::Wrong);
            } else {
                unchanged_wrong += usize::from(original == Outcome::Wrong);
            }
        }
        json!({
            "changed":changed, "changed_wrong":changed_wrong, "unchanged_wrong":unchanged_wrong,
            "repeat":repeat,
            "best_case_p":(errors == 0).then(|| exact_mcnemar_p(changed_wrong, 0)),
        })
    };
    Ok(json!({
        "n":plan.controls.len(), "protocol_sha256":plan.protocol_sha256, "control_error_cases":errors,
        "vs_anchor":bound(|c| (&c.anchor_prompt_sha256,c.anchor,c.anchor_repeat)),
        "vs_current":bound(|c| (&c.current_prompt_sha256,c.current,c.current_repeat)),
    }))
}

fn evaluate(plan: &Plan, report: &Report) -> Result<Value> {
    use Outcome::{Correct, Error};
    validate_plan(plan)?;
    let n = plan.controls.len();
    ensure!(report.rows.len() == n, "incomplete cohort");
    ensure!(
        plan.protocol_sha256 == report.protocol_sha256,
        "protocol fingerprint mismatch"
    );
    let mut groups = BTreeMap::<_, Group>::new();
    let (mut tail, mut non_tail) = (Group::default(), Group::default());
    let (mut anchor, mut current) = (Comparison::default(), Comparison::default());
    let (mut calls, mut tokens) = (0u64, 0u64);
    let mut overall = Diagnostics::default();
    let mut diagnostics = BTreeMap::<&str, Diagnostics>::new();
    let mut issues = Vec::new();
    let mut changes = Vec::new();
    let mut stable = 0;
    // The plan already has unique identifiers. Require the identical sequence.
    for (c, r) in plan.controls.iter().zip(&report.rows) {
        ensure!(c.id == r.id, "unpaired case");
        ensure!(
            c.prompt_sha256 == r.prompt_sha256,
            "prompt drift for {}",
            c.id
        );
        ensure!(
            r.main.is_subset(&c.required) && r.gateway.is_subset(&c.required),
            "invalid evidence labels for {}",
            c.id
        );
        groups.entry(&c.group).or_default().record(c, r.outcome);
        if c.tail {
            tail.record(c, r.outcome);
        } else {
            non_tail.record(c, r.outcome);
        }
        anchor.record(c.anchor, c.anchor_repeat, r.outcome);
        current.record(c.current, c.current_repeat, r.outcome);
        calls = calls
            .checked_add(r.calls)
            .ok_or_else(|| anyhow::anyhow!("call count overflow"))?;
        tokens = tokens
            .checked_add(r.tokens)
            .ok_or_else(|| anyhow::anyhow!("token count overflow"))?;
        let prior = [c.anchor, c.anchor_repeat, c.current, c.current_repeat];
        let consistent = prior == [Correct; 4];
        stable += usize::from(consistent);
        let lost_main = c.main.difference(&r.main).count();
        let lost_gateway = c.gateway.difference(&r.gateway).count();
        let stable_loss = consistent && r.outcome != Correct;
        let control_error = prior.contains(&Error);
        let candidate_error = r.outcome == Error || r.calls != 2 || r.tokens == 0;
        let persistent =
            prior == [Outcome::Wrong; 4] && r.outcome == Outcome::Wrong && !candidate_error;
        overall.record(c, r, persistent);
        diagnostics
            .entry(&c.group)
            .or_default()
            .record(c, r, persistent);
        // Keep flips separate from gate failures. A repeat can disagree even
        // when the candidate matches the original run.
        if prior.iter().any(|&before| before != r.outcome) {
            changes.push(json!({
                "id": c.id, "group": c.group, "tail": c.tail,
                "anchor": c.anchor, "anchor_repeat": c.anchor_repeat,
                "current": c.current, "current_repeat": c.current_repeat,
                "candidate": r.outcome,
            }));
        }
        if control_error || candidate_error || stable_loss || lost_main + lost_gateway > 0 {
            issues.push(
                json!({"id":c.id, "control_error":control_error, "candidate_error":candidate_error,
                "stable_loss":stable_loss, "lost_main":lost_main, "lost_gateway":lost_gateway}),
            );
        }
    }
    let mut reasons = Vec::new();
    if calls > plan.max_calls || tokens > plan.max_tokens {
        reasons.push("candidate exceeded budget".to_owned());
    }
    if !issues.is_empty() {
        reasons.push("case-level checks failed".to_owned());
    }
    for (name, group) in &groups {
        group.check(name, &mut reasons);
    }
    tail.check("tail", &mut reasons);
    non_tail.check("non_tail", &mut reasons);
    let a = anchor.check("anchor", &mut reasons);
    let b = current.check("current", &mut reasons);
    let correct: usize = groups.values().map(|g| g.candidate).sum();
    Ok(
        json!({"passed": reasons.is_empty(), "reasons":reasons, "n":n, "correct":correct,
        "groups":groups, "tail":tail, "non_tail":non_tail,
        "diagnostics":{"all":overall,"groups":diagnostics},
        "stable":stable, "issues":issues, "changes":changes, "anchor":a, "current":b,
        "calls":calls, "tokens":tokens, "protocol_sha256":plan.protocol_sha256}),
    )
}

fn load_plan(args: &PlanArgs) -> Result<Plan> {
    let plan = fs::read(&args.plan)?;
    ensure!(
        sha256_hex(&plan) == args.plan_sha256,
        "plan fingerprint mismatch"
    );
    Ok(serde_json::from_slice(&plan)?)
}

fn write_result(args: &PlanArgs, result: &mut Value) -> Result<()> {
    result["plan_sha256"] = json!(args.plan_sha256);
    write_private_json(&args.out, result, true)
}

pub(super) fn inspect(args: &PlanArgs) -> Result<()> {
    write_result(args, &mut preflight(&load_plan(args)?)?)
}

pub(super) fn run(args: &GuardArgs) -> Result<()> {
    let plan = load_plan(&args.files)?;
    let report = fs::read(&args.report)?;
    let mut verdict = evaluate(&plan, &serde_json::from_slice(&report)?)?;
    verdict["report_sha256"] = json!(sha256_hex(&report));
    write_result(&args.files, &mut verdict)?;
    ensure!(
        verdict["passed"] == true,
        "LongMemEval guard failed. See {}",
        args.files.out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Outcome::{Correct, Error, Wrong};

    #[test]
    fn keep_diagnostics_private_and_never_replace_a_verdict() {
        let args = PlanArgs {
            plan: PathBuf::from("frozen.json"),
            plan_sha256: sha256_hex(b"frozen"),
            out: std::env::temp_dir().join(format!("longmemeval-{}.json", uuid::Uuid::new_v4())),
        };
        let mut result = json!({"passed":false});
        write_result(&args, &mut result).unwrap();
        assert!(write_result(&args, &mut json!({"passed":true})).is_err());
        let saved: Value = serde_json::from_slice(&fs::read(&args.out).unwrap()).unwrap();
        assert_eq!(
            saved,
            json!({"plan_sha256":args.plan_sha256,"passed":false})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&args.out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_file(args.out).unwrap();
    }

    fn cohort() -> (Plan, Report) {
        let protocol_sha256 = sha256_hex(b"frozen");
        let mut controls = Vec::new();
        let mut rows = Vec::new();
        for i in 0..210 {
            let id = sha256_hex(format!("input-{i}").as_bytes());
            let prompt_sha256 = sha256_hex(format!("prompt-{i}").as_bytes());
            let base = if i < 14 { Wrong } else { Correct };
            let required = if GROUPS[i % 7] == "abstention" {
                BTreeSet::new()
            } else {
                BTreeSet::from(["first".into(), "second".into()])
            };
            let main = required.iter().take(1).cloned().collect::<BTreeSet<_>>();
            let gateway = required.clone();
            controls.push(Control {
                id: id.clone(),
                group: GROUPS[i % 7].into(),
                tail: false,
                prompt_sha256: prompt_sha256.clone(),
                anchor_prompt_sha256: sha256_hex(format!("anchor-{i}").as_bytes()),
                current_prompt_sha256: sha256_hex(format!("current-{i}").as_bytes()),
                required,
                anchor: base,
                anchor_repeat: base,
                current: base,
                current_repeat: base,
                main: main.clone(),
                gateway: gateway.clone(),
            });
            rows.push(Row {
                id,
                prompt_sha256,
                outcome: Correct,
                calls: 2,
                tokens: 100,
                main,
                gateway,
            });
        }
        (
            Plan {
                protocol_sha256: protocol_sha256.clone(),
                max_calls: 420,
                max_tokens: 21000,
                controls,
            },
            Report {
                protocol_sha256,
                rows,
            },
        )
    }

    #[test]
    fn paired_improvement_must_exceed_repeat_noise() {
        let (mut p, r) = cohort();
        assert_eq!(evaluate(&p, &r).unwrap()["passed"], true);
        for c in &mut p.controls {
            c.current_repeat = Correct;
        }
        assert_eq!(evaluate(&p, &r).unwrap()["passed"], false);
    }

    #[test]
    fn higher_total_cannot_hide_group_or_stable_losses() {
        let (mut p, mut r) = cohort();
        r.rows[14].outcome = Wrong;
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["correct"], 209);
        assert_eq!(v["issues"][0]["stable_loss"], true);
        assert_eq!(v["passed"], false);
        // Anchor already got every question in group zero right. A repeat
        // missed this one, so only the per-group gate should now block it.
        for i in [0, 7] {
            p.controls[i].anchor = Correct;
        }
        p.controls[14].anchor_repeat = Wrong;
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["issues"], json!([]));
        assert_eq!(v["reasons"], json!(["abstention: accuracy dropped"]));
    }

    #[test]
    fn opposite_flips_in_one_group_cannot_mask_a_tail_loss() {
        let (mut p, mut r) = cohort();
        p.controls[15].tail = true;
        p.controls[15].current_repeat = Wrong;
        r.rows[15].outcome = Wrong;
        r.rows[8].outcome = Wrong;
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["reasons"], json!(["tail: accuracy dropped"]));
        assert_eq!(v["tail"]["n"], 1);
        assert_eq!(v["non_tail"]["n"], 209);
        assert_eq!(v["tail"]["vs_anchor"]["losses"], 1);
        let group = &v["groups"]["knowledge-update"];
        assert_eq!(group["current"], group["candidate"]);
        assert_eq!(group["vs_current"], json!({"gains":1,"losses":1}));
    }

    #[test]
    fn tail_gains_cannot_pay_for_losses_elsewhere() {
        let (mut p, mut r) = cohort();
        for c in &mut p.controls[..14] {
            if c.group == "abstention" {
                c.anchor = Correct;
                c.current = Correct;
            } else {
                c.tail = true;
            }
        }
        p.controls[15].anchor_repeat = Wrong;
        r.rows[15].outcome = Wrong;
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["reasons"], json!(["non_tail: accuracy dropped"]));
        assert_eq!(v["tail"]["vs_current"]["gains"], 12);
        assert_eq!(v["non_tail"]["vs_current"]["losses"], 1);
    }

    #[test]
    fn require_explicit_frozen_tail_membership() {
        let (mut p, r) = cohort();
        p.controls[0].tail = true;
        assert!(evaluate(&p, &r).is_err());
        let missing = json!({
            "id": "case", "group": "knowledge-update", "prompt_sha256": "prompt",
            "anchor": "wrong", "anchor_repeat": "wrong", "current": "correct",
            "anchor_prompt_sha256": "digest", "current_prompt_sha256": "digest", "required": ["m"],
            "current_repeat": "correct", "main": [], "gateway": []
        });
        assert!(serde_json::from_value::<Control>(missing).is_err());
    }

    #[test]
    fn report_flips_and_repeat_disagreement_without_new_gate_failures() {
        let (mut p, mut r) = cohort();
        // Same group, opposite changes. Only the anchor repeat missed
        // the second case, so it is outside the common protected set.
        p.controls[15].anchor_repeat = Wrong;
        r.rows[15].outcome = Wrong;
        p.controls[16].current_repeat = Wrong;
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["passed"], true);
        assert_eq!(v["issues"], json!([]));
        let changes = v["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 16);
        assert_eq!(changes[1]["current"], "wrong");
        assert_eq!(changes[1]["candidate"], "correct");
        assert_eq!(changes[14]["id"], p.controls[15].id);
        assert_eq!(changes[14]["current_repeat"], "correct");
        assert_eq!(changes[14]["candidate"], "wrong");
        assert_eq!(changes[15]["current_repeat"], "wrong");
        assert_eq!(changes[15]["current"], "correct");
        assert_eq!(changes[15]["candidate"], "correct");
    }

    #[test]
    fn equal_evidence_counts_cannot_mask_swapped_messages() {
        let (p, mut r) = cohort();
        r.rows[1].main = BTreeSet::from(["second".into()]);
        r.rows[2].gateway.clear();
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["passed"], false);
        assert_eq!(v["issues"][0]["lost_main"], 1);
        assert_eq!(v["issues"][1]["lost_gateway"], 2);
    }

    #[test]
    fn errors_and_overruns_block_even_with_enough_correct_answers() {
        let (mut p, mut r) = cohort();
        r.rows[0].outcome = Error;
        p.controls[1].current_repeat = Error;
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["correct"], 209);
        assert_eq!(v["issues"][0]["candidate_error"], true);
        assert_eq!(v["issues"][1]["control_error"], true);
        assert_eq!(v["changes"][0]["candidate"], "error");
        assert_eq!(v["changes"][1]["current_repeat"], "error");
        assert_eq!(v["passed"], false);
        let (p, mut r) = cohort();
        r.rows[0].tokens += 1;
        assert_eq!(evaluate(&p, &r).unwrap()["passed"], false);
    }

    #[test]
    fn repeated_miss_with_all_marks_is_not_a_lost_source() {
        let (p, mut r) = cohort();
        r.rows[2].outcome = Wrong;
        let v = evaluate(&p, &r).unwrap();
        assert!(v["issues"].as_array().unwrap().is_empty());
        assert!(
            !v["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == r.rows[2].id)
        );
        let group = &v["diagnostics"]["groups"]["multi-session"];
        assert_eq!(group["gateway"]["complete"]["wrong"], 1);
        assert_eq!(
            group["gateway"]["complete"]["persistent_misses"],
            json!([r.rows[2].id])
        );
        assert_eq!(group["main"]["partial"]["wrong"], 1);
        assert_eq!(group["main"]["complete"]["wrong"], 0);
        assert_eq!(
            v["diagnostics"]["all"]["gateway"]["unmarked"]["correct"],
            30
        );
    }

    #[test]
    fn separate_unchanged_input_noise_from_changed_input_flips() {
        let (mut p, mut r) = cohort();
        p.controls[2].current_prompt_sha256 = p.controls[2].prompt_sha256.clone();
        p.controls[2].current_repeat = Correct;
        p.controls[9].anchor_prompt_sha256 = p.controls[9].prompt_sha256.clone();
        r.rows[16].outcome = Wrong;
        let v = evaluate(&p, &r).unwrap();
        let group = &v["diagnostics"]["groups"]["multi-session"];
        let same = &group["vs_current"]["unchanged"];
        assert_eq!(same["n"], 1);
        assert_eq!(same["candidate"]["gains"], 1);
        assert_eq!(same["repeat"]["gains"], 1);
        assert_eq!(group["vs_anchor"]["unchanged"]["repeat"]["gains"], 0);
        assert_eq!(group["vs_current"]["changed"]["candidate"]["losses"], 1);
        assert_eq!(group["vs_current"]["changed"]["n"], 29);
        assert_eq!(v["passed"], false);
    }

    #[test]
    fn shared_gaps_and_execution_errors_are_reported_without_conflating_them() {
        let (mut p, mut r) = cohort();
        p.controls[2].gateway.clear();
        r.rows[2].gateway.clear();
        r.rows[2].outcome = Wrong;
        r.rows[9].outcome = Error;
        let v = evaluate(&p, &r).unwrap();
        let g = &v["diagnostics"]["groups"]["multi-session"]["gateway"];
        assert_eq!(g["missing"]["persistent_misses"], json!([r.rows[2].id]));
        assert_eq!(g["complete"]["errors"], 1);
        assert_eq!(g["complete"]["wrong"], 0);
        assert_eq!(g["complete"]["persistent_misses"], json!([]));
        assert_eq!(v["issues"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn missing_or_unknown_labels_and_input_digests_are_invalid() {
        let (mut p, mut r) = cohort();
        r.rows[1].gateway.insert("outside".into());
        assert!(evaluate(&p, &r).is_err());
        r.rows[1].gateway.remove("outside");
        p.controls[2].required.clear();
        assert!(evaluate(&p, &r).is_err());
        let (mut p, r) = cohort();
        p.controls[0].required.insert("stray".into());
        assert!(evaluate(&p, &r).is_err());
        p.controls[0].required.clear();
        p.controls[2].current_prompt_sha256.clear();
        assert!(evaluate(&p, &r).is_err());
        p.controls[2].current_prompt_sha256 = sha256_hex(b"current");
        p.controls[2].anchor_prompt_sha256 = "Z".repeat(64);
        assert!(evaluate(&p, &r).is_err());
    }

    #[test]
    fn reject_repeated_or_blank_message_identifiers_during_deserialization() {
        let mut data = json!({
            "id":"digest","prompt_sha256":"digest","outcome":"wrong","calls":2,"tokens":88,
            "main":["m"],"gateway":["m"]
        });
        assert!(serde_json::from_value::<Row>(data.clone()).is_ok());
        for invalid in [json!(["m", "m"]), json!([" "]), json!([" m"])] {
            data["gateway"] = invalid;
            assert!(serde_json::from_value::<Row>(data.clone()).is_err());
        }
    }

    #[test]
    fn preflight_bounds_changed_inputs_without_evaluating_a_candidate() {
        let (mut p, _) = cohort();
        for (i, c) in p.controls.iter_mut().enumerate() {
            if !(1..=5).contains(&i) && i != 20 {
                c.current_prompt_sha256 = c.prompt_sha256.clone();
            }
            if i >= 6 {
                c.anchor_prompt_sha256 = c.prompt_sha256.clone();
            }
        }
        let v = preflight(&p).unwrap();
        assert!(v.get("passed").is_none());
        let now = &v["vs_current"];
        assert_eq!(now["changed"], 6);
        assert_eq!(now["changed_wrong"], 5);
        assert_eq!(now["unchanged_wrong"], 9);
        assert!((now["best_case_p"].as_f64().unwrap() - 0.0625).abs() < 1e-10);
        let anchor = &v["vs_anchor"];
        assert_eq!(anchor["changed_wrong"], 6);
        assert!((anchor["best_case_p"].as_f64().unwrap() - 0.03125).abs() < 1e-10);
        p.controls[1].current_repeat = Error;
        assert_eq!(preflight(&p).unwrap()["control_error_cases"], 1);
        assert!(preflight(&p).unwrap()["vs_current"]["best_case_p"].is_null());
    }

    #[test]
    fn preflight_and_guard_require_the_same_complete_plan() {
        let (mut p, r) = cohort();
        for c in &mut p.controls {
            c.current_prompt_sha256 = c.prompt_sha256.clone();
        }
        assert_eq!(preflight(&p).unwrap()["vs_current"]["best_case_p"], 1.0);
        p.controls[1].group = p.controls[2].group.clone();
        assert!(preflight(&p).is_err());
        assert!(evaluate(&p, &r).is_err());
        let (mut p, r) = cohort();
        p.controls[2].id = p.controls[0].id.clone();
        assert!(preflight(&p).is_err());
        assert!(evaluate(&p, &r).is_err());
        let (mut p, _) = cohort();
        p.controls[2].required.clear();
        assert!(preflight(&p).is_err());
    }

    #[test]
    fn reject_protocol_prompt_and_denominator_drift() {
        let (mut p, mut r) = cohort();
        r.protocol_sha256 = sha256_hex(b"other");
        assert!(evaluate(&p, &r).is_err());
        r.protocol_sha256 = p.protocol_sha256.clone();
        r.rows.swap(0, 1);
        assert!(evaluate(&p, &r).is_err());
        r.rows.swap(0, 1);
        r.rows[1].prompt_sha256 = sha256_hex(b"other prompt");
        assert!(evaluate(&p, &r).is_err());
        r.rows[1].prompt_sha256 = p.controls[1].prompt_sha256.clone();
        r.rows[1].id = r.rows[0].id.clone();
        p.controls[1].id = r.rows[0].id.clone();
        assert!(evaluate(&p, &r).is_err());
        r.rows.pop();
        assert!(evaluate(&p, &r).is_err());
    }
}
