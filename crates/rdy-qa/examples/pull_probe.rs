//! The command line of the pull probe ([`rdy_qa::sync_hub::pull_probe_run`]):
//!
//! ```text
//! cargo run --release -p rdy-qa --example pull_probe -- \
//!     --dump <full dump> --runs <n> --mode one-landing|no-change
//! ```
//!
//! It prints one line per run: the pull's total time, then each of its requests with the fixture
//! hub's own time for it. It writes in scratch directories only, and its only network is
//! loopback.

use clap::{Parser, ValueEnum};
use rdy_qa::sync_hub::{PullProbeMode, pull_probe_run};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "pull_probe")]
struct Args {
    /// The full dump of a project, which the loopback hub serves.
    #[arg(long)]
    dump: PathBuf,
    /// How many pulls to time.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    runs: u32,
    /// What the hub's project gets before each pull.
    #[arg(long)]
    mode: Mode,
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    OneLanding,
    NoChange,
}

fn ms(t: Duration) -> f64 {
    t.as_secs_f64() * 1000.0
}

fn main() {
    let args = Args::parse();
    let mode = match args.mode {
        Mode::OneLanding => PullProbeMode::OneLanding,
        Mode::NoChange => PullProbeMode::NoChange,
    };
    let runs = match pull_probe_run(&args.dump, args.runs as usize, mode) {
        Ok(runs) => runs,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    for (i, run) in runs.iter().enumerate() {
        let requests: Vec<String> = run
            .requests
            .iter()
            .map(|q| format!("{} {:.3}", q.route(), ms(q.elapsed)))
            .collect();
        println!(
            "{} run {}: total {:.3} ms; hub ms: {}",
            mode.word(),
            i + 1,
            ms(run.total),
            requests.join(", ")
        );
    }
}
