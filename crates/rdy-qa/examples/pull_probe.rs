//! The command line of the pull probe ([`rdy_qa::sync_hub::pull_probe_run_with`]):
//!
//! ```text
//! cargo run --release -p rdy-qa --example pull_probe -- \
//!     --dump <full dump> --runs <n> --mode one-landing|no-change [--walk full|cursor]
//! ```
//!
//! `--walk full`, the default, is the baseline: the fixture hub walks each pull's history in
//! full. `--walk cursor` has the hub keep each client's cursor of its last complete pull and
//! prepare each pull with it ([`rdy_qa::sync_hub::Hub::keep_cursors`]), so the two runs show the
//! cursor's gain.
//!
//! It prints one request line per run: the pull's total time, then each of its requests with the
//! fixture hub's own time for it. Then it prints one phase line per run: each phase of the
//! client (`client.<phase>`) and of the hub's known and get steps (`known.<phase>`,
//! `get.<phase>`) with its time in milliseconds, and `x<n>` when it was entered `n` times, more
//! than once. A phase's time is its own, without the phases inside it: the client's phases add
//! up to the total (`client.known` and `client.get` are waits for the hub's replies, and what
//! the client does around them), and the phases of each hub step to the hub's time for its
//! requests. Last it prints one walk line per run: the records the hub's history walks read for
//! the pull's known and get requests, and how many of those walks took the client's cursor. It
//! writes in scratch directories only, and its only network is loopback.

use clap::{Parser, ValueEnum};
use rdy_qa::sync_hub::{PullProbeMode, pull_probe_run_with};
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
    /// How the hub walks each pull's history: in full (the baseline), or from the client's
    /// cursor of its last complete pull.
    #[arg(long, value_enum, default_value_t = Walk::Full)]
    walk: Walk,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Walk {
    Full,
    Cursor,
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
    let cursors = args.walk == Walk::Cursor;
    let runs = match pull_probe_run_with(&args.dump, args.runs as usize, mode, cursors) {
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
    for (i, run) in runs.iter().enumerate() {
        let phases: Vec<String> = run
            .phases
            .iter()
            .map(|p| {
                let times = match p.entered {
                    0 | 1 => String::new(),
                    n => format!(" x{n}"),
                };
                format!("{} {:.3}{times}", p.name, ms(p.elapsed))
            })
            .collect();
        println!(
            "{} run {}: phase ms: {}",
            mode.word(),
            i + 1,
            phases.join(", ")
        );
    }
    let walk = if cursors { "cursor" } else { "full" };
    for (i, run) in runs.iter().enumerate() {
        println!(
            "{} run {}: {walk} walk: known reads {}, get reads {}, cursor walks {}",
            mode.word(),
            i + 1,
            run.known_walk_reads,
            run.get_walk_reads,
            run.cursor_walks
        );
    }
}
