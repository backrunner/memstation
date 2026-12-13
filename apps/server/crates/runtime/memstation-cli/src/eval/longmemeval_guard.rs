//! Offline only. No control result, question group or evidence label reaches retrieval.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::PathBuf,
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::sha256_hex;
use crate::eval_runner::{binomial_upper_tail, exact_mcnemar_p};

#[derive(Debug, Clone, clap::Args)]
pub struct GuardArgs {
    #[arg(long)]
    plan: PathBuf,
    #[arg(long)]
    plan_sha256: String,
    #[arg(long)]
    report: PathBuf,
    /// Write a new verdict even when the quality check fails.
    #[arg(long)]
    out: PathBuf,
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
    anchor: Outcome,
    anchor_repeat: Outcome,
    current: Outcome,
    current_repeat: Outcome,
    // Union of marked messages visible in either control on each surface.
    main: BTreeSet<String>,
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
    main: BTreeSet<String>,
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

fn evaluate(plan: &Plan, report: &Report) -> Result<Value> {
    use Outcome::{Correct, Error};
    let n = plan.controls.len();
    ensure!(n >= 200 && report.rows.len() == n, "incomplete cohort");
    ensure!(
        is_digest(&plan.protocol_sha256) && plan.protocol_sha256 == report.protocol_sha256,
        "protocol fingerprint mismatch"
    );
    let mut ids = BTreeSet::new();
    let mut groups = BTreeMap::<_, Group>::new();
    let (mut tail, mut non_tail) = (Group::default(), Group::default());
    let (mut anchor, mut current) = (Comparison::default(), Comparison::default());
    let (mut calls, mut tokens) = (0u64, 0u64);
    let mut issues = Vec::new();
    let mut changes = Vec::new();
    let mut stable = 0;
    // Both journals must follow the frozen order. A zip alone cannot detect duplicates.
    for (c, r) in plan.controls.iter().zip(&report.rows) {
        ensure!(
            is_digest(&c.id) && ids.insert(&c.id) && c.id == r.id,
            "invalid or unpaired case"
        );
        ensure!(
            is_digest(&c.prompt_sha256) && c.prompt_sha256 == r.prompt_sha256,
            "prompt drift for {}",
            c.id
        );
        ensure!(GROUPS.contains(&c.group.as_str()), "unknown group");
        ensure!(
            !c.tail || c.group != "abstention",
            "abstention has no marked evidence"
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
    ensure!(
        groups.len() == GROUPS.len() && groups.values().all(|g| g.n * GROUPS.len() == n),
        "expected seven balanced groups"
    );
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
        "stable":stable, "issues":issues, "changes":changes, "anchor":a, "current":b,
        "calls":calls, "tokens":tokens, "protocol_sha256":plan.protocol_sha256}),
    )
}

pub(super) fn run(args: &GuardArgs) -> Result<()> {
    let plan = fs::read(&args.plan)?;
    ensure!(
        sha256_hex(&plan) == args.plan_sha256,
        "plan fingerprint mismatch"
    );
    let report = fs::read(&args.report)?;
    let mut verdict = evaluate(
        &serde_json::from_slice(&plan)?,
        &serde_json::from_slice(&report)?,
    )?;
    verdict["plan_sha256"] = json!(args.plan_sha256);
    verdict["report_sha256"] = json!(sha256_hex(&report));
    let mut out = fs::File::create_new(&args.out)?;
    writeln!(out, "{}", serde_json::to_string_pretty(&verdict)?)?;
    ensure!(
        verdict["passed"] == true,
        "LongMemEval guard failed. See {}",
        args.out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Outcome::{Correct, Error, Wrong};

    fn cohort() -> (Plan, Report) {
        let protocol_sha256 = sha256_hex(b"frozen");
        let mut controls = Vec::new();
        let mut rows = Vec::new();
        for i in 0..210 {
            let id = sha256_hex(format!("input-{i}").as_bytes());
            let prompt_sha256 = sha256_hex(format!("prompt-{i}").as_bytes());
            let base = if i < 14 { Wrong } else { Correct };
            let main = BTreeSet::from(["first".into()]);
            let gateway = BTreeSet::from(["second".into()]);
            controls.push(Control {
                id: id.clone(),
                group: GROUPS[i % 7].into(),
                tail: false,
                prompt_sha256: prompt_sha256.clone(),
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
        r.rows[1].main = BTreeSet::from(["replacement".into()]);
        r.rows[2].gateway.clear();
        let v = evaluate(&p, &r).unwrap();
        assert_eq!(v["passed"], false);
        assert_eq!(v["issues"][0]["lost_main"], 1);
        assert_eq!(v["issues"][1]["lost_gateway"], 1);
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
