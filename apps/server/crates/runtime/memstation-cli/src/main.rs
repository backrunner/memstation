//! MemStation unified single-binary pure-Rust CLI.
//!
//! Wires all MemStation subsystems into a single executable:
//! `serve`, `worker`, `scheduler`, `migrate`, `seed`, `extractor`, `reranker`,
//! `prepare-reranker`, `integration`, and `eval`.

mod bootstrap;
mod commands;
mod eval;
mod eval_runner;
mod prepare_reranker;
mod reranker;

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::commands::{
    ExtractorArgs, MigrateArgs, SchedulerArgs, SeedArgs, ServeArgs, WorkerArgs, run_extractor,
    run_migrate, run_scheduler, run_seed, run_serve, run_worker,
};
use crate::eval::{EvalCommand, IntegrationCommand, run_eval, run_integration};
use crate::prepare_reranker::{PrepareRerankerArgs, run_prepare_reranker};
use crate::reranker::{RerankerArgs, run_reranker};

#[derive(Debug, Parser)]
#[command(
    name = "memstation",
    version,
    about = "MemStation AI Gateway, Memory System, and Admin Plane runtime",
    propagate_version = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run HTTP, GraphQL, and gRPC gateway, memory, and admin APIs.
    Serve(ServeArgs),
    /// Run background memory job worker consumers.
    Worker(WorkerArgs),
    /// Run periodic outbox relay, conversation timeout, retry promotion, and recovery scheduler.
    Scheduler(SchedulerArgs),
    /// Execute versioned PostgreSQL SQL migrations.
    Migrate(MigrateArgs),
    /// Seed default admin, workspace, bootstrap agent, API key, and settings (or --verify-recovery).
    Seed(SeedArgs),
    /// Run standalone pure-Rust ONNX Runtime GLiNER entity & routing extractor HTTP server.
    Extractor(ExtractorArgs),
    /// Run standalone loopback HTTP reranker & causal embeddings server backed by memstation-metal.
    Reranker(RerankerArgs),
    /// Adapt a trained Qwen3 Reranker GGUF file into llama.cpp rank-classification format.
    PrepareReranker(PrepareRerankerArgs),
    /// Run live integration verification scenarios against a MemStation deployment.
    Integration {
        #[command(subcommand)]
        command: IntegrationCommand,
    },
    /// Prepare, summarize, and seal memory evaluation cohorts without dropping failures.
    Eval {
        #[command(subcommand)]
        command: EvalCommand,
    },
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Serve(args) => run_serve(args).await,
        Commands::Worker(args) => run_worker(args).await,
        Commands::Scheduler(args) => run_scheduler(args).await,
        Commands::Migrate(args) => run_migrate(args).await,
        Commands::Seed(args) => run_seed(args).await,
        Commands::Extractor(args) => run_extractor(args).await,
        Commands::Reranker(args) => run_reranker(args).await,
        Commands::PrepareReranker(args) => run_prepare_reranker(args),
        Commands::Integration { command } => run_integration(command).await,
        Commands::Eval { command } => run_eval(command).await,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("memstation: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{EvalCommand, ExternalTracks, IntegrationCommand};

    #[test]
    fn clap_parses_all_operational_and_eval_subcommands() {
        let serve = Cli::try_parse_from([
            "memstation",
            "serve",
            "--port",
            "8181",
            "--grpc-port",
            "9191",
        ])
        .unwrap();
        match serve.command {
            Commands::Serve(a) => {
                assert_eq!(a.port, Some(8181));
                assert_eq!(a.grpc_port, Some(9191));
            }
            _ => panic!("expected serve"),
        }

        let worker = Cli::try_parse_from(["memstation", "worker", "--concurrency", "8"]).unwrap();
        assert!(matches!(worker.command, Commands::Worker(a) if a.concurrency == 8));

        let sched =
            Cli::try_parse_from(["memstation", "scheduler", "--relay-interval-ms", "500"]).unwrap();
        assert!(matches!(sched.command, Commands::Scheduler(a) if a.relay_interval_ms == 500));

        let mig = Cli::try_parse_from([
            "memstation",
            "migrate",
            "--database-url",
            "postgres://localhost/memstation",
            "--migrations-dir",
            "./migrations",
        ])
        .unwrap();
        assert!(matches!(mig.command, Commands::Migrate(_)));

        let seed_rec = Cli::try_parse_from(["memstation", "seed", "--verify-recovery"]).unwrap();
        assert!(matches!(seed_rec.command, Commands::Seed(a) if a.verify_recovery));

        let ext = Cli::try_parse_from([
            "memstation",
            "extractor",
            "--host",
            "127.0.0.1",
            "--port",
            "8092",
            "--token",
            "tok-1234567890123456",
            "--model",
            "urchade/gliner_multi-v2.1",
            "--revision",
            "0123456789abcdef0123456789abcdef01234567",
        ])
        .unwrap();
        assert!(matches!(ext.command, Commands::Extractor(a) if a.port == 8092));

        let rr = Cli::try_parse_from([
            "memstation",
            "reranker",
            "--host",
            "127.0.0.1",
            "--port",
            "18082",
            "--model",
            "mlx-community/Qwen3-Reranker-0.6B-mxfp8",
        ])
        .unwrap();
        assert!(matches!(rr.command, Commands::Reranker(a) if a.port == 18082));

        let prep_rr = Cli::try_parse_from([
            "memstation",
            "prepare-reranker",
            "/tmp/src.gguf",
            "/tmp/dst.gguf",
        ])
        .unwrap();
        assert!(matches!(prep_rr.command, Commands::PrepareReranker(_)));

        let integ =
            Cli::try_parse_from(["memstation", "integration", "two-groups", "--dry-run"]).unwrap();
        assert!(matches!(
            integ.command,
            Commands::Integration {
                command: IntegrationCommand::TwoGroups(a)
            } if a.dry_run
        ));

        let eval_prof = Cli::try_parse_from([
            "memstation",
            "eval",
            "summarize-profile",
            "--profile",
            "/tmp/p",
            "--parent",
            "/tmp/parent",
        ])
        .unwrap();
        assert!(matches!(
            eval_prof.command,
            Commands::Eval {
                command: EvalCommand::SummarizeProfile(_)
            }
        ));

        let eval_reg = Cli::try_parse_from([
            "memstation",
            "eval",
            "summarize-regression",
            "--run",
            "/tmp/run",
        ])
        .unwrap();
        assert!(matches!(
            eval_reg.command,
            Commands::Eval {
                command: EvalCommand::SummarizeRegression(_)
            }
        ));

        let eval_ext = Cli::try_parse_from([
            "memstation",
            "eval",
            "summarize-external",
            "--run",
            "/tmp/run",
        ])
        .unwrap();
        assert!(matches!(
            eval_ext.command,
            Commands::Eval {
                command: EvalCommand::SummarizeExternal(_)
            }
        ));

        let eval_seal = Cli::try_parse_from([
            "memstation",
            "eval",
            "seal-external",
            "--run",
            "/tmp/run",
            "--process-exit-code",
            "0",
        ])
        .unwrap();
        assert!(matches!(
            eval_seal.command,
            Commands::Eval {
                command: EvalCommand::SealExternal(a)
            } if a.process_exit_code == 0
        ));

        let eval_prep_ext = Cli::try_parse_from([
            "memstation",
            "eval",
            "prepare-external",
            "--output",
            "/tmp/out",
            "--tracks",
            "longmemeval",
            "--per-group",
            "6",
        ])
        .unwrap();
        assert!(matches!(
            eval_prep_ext.command,
            Commands::Eval {
                command: EvalCommand::PrepareExternal(a)
            } if a.tracks == ExternalTracks::Longmemeval && a.per_group == 6
        ));

        let eval_prep_reg = Cli::try_parse_from([
            "memstation",
            "eval",
            "prepare-regression",
            "--output",
            "/tmp/out",
            "--locomo-results",
            "/tmp/r1.json",
            "--locomo-dataset",
            "/tmp/locomo.json",
            "--longmem-run",
            "/tmp/lm",
            "--arena-run",
            "/tmp/arena",
        ])
        .unwrap();
        assert!(matches!(
            eval_prep_reg.command,
            Commands::Eval {
                command: EvalCommand::PrepareRegression(_)
            }
        ));

        let eval_run = Cli::try_parse_from([
            "memstation",
            "eval",
            "run",
            "--format",
            "locomo",
            "--locomo-skip-category-five=false",
            "--perf-smoke",
            "--enforce-smoke",
        ])
        .unwrap();
        assert!(matches!(
            eval_run.command,
            Commands::Eval {
                command: EvalCommand::Run(a)
            } if !a.locomo_skip_category_five && a.perf_smoke && a.enforce_smoke
        ));

        let eval_rec = Cli::try_parse_from([
            "memstation",
            "eval",
            "recovery",
            "--conversations",
            "32",
            "--max-drain",
            "10s",
        ])
        .unwrap();
        assert!(matches!(
            eval_rec.command,
            Commands::Eval {
                command: EvalCommand::Recovery(a)
            } if a.conversations == 32 && a.max_drain == "10s"
        ));

        let eval_sl = Cli::try_parse_from([
            "memstation",
            "eval",
            "store-load",
            "--base-url",
            "http://127.0.0.1:8080",
            "--rows",
            "100",
            "--requests",
            "20",
        ])
        .unwrap();
        assert!(matches!(
            eval_sl.command,
            Commands::Eval {
                command: EvalCommand::StoreLoad(a)
            } if a.rows == 100 && a.requests == 20
        ));

        let eval_lr = Cli::try_parse_from([
            "memstation",
            "eval",
            "live-replay",
            "--base-url",
            "http://127.0.0.1:8080",
            "--concurrency",
            "4",
        ])
        .unwrap();
        assert!(matches!(
            eval_lr.command,
            Commands::Eval {
                command: EvalCommand::LiveReplay(a)
            } if a.concurrency == 4
        ));

        let eval_qa = Cli::try_parse_from([
            "memstation",
            "eval",
            "qa-eval",
            "--hypotheses",
            "/tmp/hyp.jsonl",
            "--judge-model",
            "gpt-4o-mini",
        ])
        .unwrap();
        assert!(matches!(
            eval_qa.command,
            Commands::Eval {
                command: EvalCommand::QaEval(a)
            } if a.judge_model == "gpt-4o-mini"
        ));

        let eval_lg = Cli::try_parse_from([
            "memstation",
            "eval",
            "locomo-guard",
            "--baseline",
            "/tmp/base.json",
            "--candidate",
            "/tmp/cand.json",
            "--max-regression",
            "0.05",
        ])
        .unwrap();
        assert!(matches!(
            eval_lg.command,
            Commands::Eval {
                command: EvalCommand::LocomoGuard(a)
            } if (a.max_regression - 0.05).abs() < 1e-9
        ));

        let eval_lp = Cli::try_parse_from([
            "memstation",
            "eval",
            "locomo-pipeline",
            "--dataset",
            "/tmp/locomo.json",
            "--out",
            "/tmp/out",
            "--prefix",
            "eval-test",
            "--semantic-episodes=true",
            "--refine-evidence=false",
            "--code-revision",
            "abc123",
        ])
        .unwrap();
        assert!(matches!(
            eval_lp.command,
            Commands::Eval {
                command: EvalCommand::LocomoPipeline(a)
            } if a.semantic_episodes && !a.refine_evidence && a.code_revision == "abc123"
        ));
    }
}
