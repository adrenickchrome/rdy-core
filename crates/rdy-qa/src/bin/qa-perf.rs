use rdy_qa::perf::{Measure, PerfMode, perf_mode};
use std::io::Write;

/// The exit code of a gate run that has rows and a failure: the gate compares the rows and fails
/// the run. Exit 1 is a failure with no rows.
const EXIT_ROWS_AND_FAILURE: i32 = 3;

/// The gate mode on its steps: the rows, and what failed. `config` checks the sync input before
/// the workload; after a bad one the workload still runs and `sync` does not. `sync` appends its
/// rows to the workload's.
fn gate_mode(
    config: impl FnOnce() -> Result<(), String>,
    workload: impl FnOnce() -> Vec<Measure>,
    sync: impl FnOnce(&mut Vec<Measure>) -> Result<(), String>,
) -> (Vec<Measure>, Option<String>) {
    let checked = config();
    let mut rows = workload();
    let error = checked.and_then(|()| sync(&mut rows)).err();
    (rows, error)
}

/// Prints the rows as JSON on `out` and a failure on `err`; returns the exit code. The failure
/// is the last line on `err`, which the gate puts in its note.
fn finish(
    rows: &[Measure],
    error: Option<&str>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> i32 {
    writeln!(out, "{}", serde_json::to_string(rows).expect("json")).expect("stdout");
    match error {
        Some(e) => {
            writeln!(err, "{e}").expect("stderr");
            EXIT_ROWS_AND_FAILURE
        }
        None => 0,
    }
}

fn main() {
    // first, while this process has one thread: the diagram crate's variables never reach it
    rdy_daemon::sys::scrub_mmdflux_environment_at_startup();
    // an argument that is not UTF-8 is not the flag, so it gets the usage text
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.into_string().unwrap_or_default())
        .collect();
    let mode = match perf_mode(&args) {
        Ok(mode) => mode,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    let (measures, failure) = match mode {
        PerfMode::Gate => {
            // the two sync rows run only here, never in `run_workload`; an absent or wrong
            // input fails the run, it never skips the rows
            // a closure, not the function: a source test of this arm reads the call
            #[allow(clippy::redundant_closure)]
            let (rows, failure) = gate_mode(
                rdy_qa::sync_perf::check_config,
                || rdy_qa::perf::run_workload(),
                |rows| rdy_qa::sync_perf::measure().map(|sync| rows.extend(sync)),
            );
            if let (true, Some(e)) = (rows.is_empty(), &failure) {
                eprintln!("{e}");
                std::process::exit(1);
            }
            (rows, failure)
        }
        PerfMode::Renderer10k => (rdy_qa::perf::renderer_10k(), None),
    };
    let code = finish(
        &measures,
        failure.as_deref(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn row(op: &str) -> Measure {
        Measure {
            op: op.into(),
            median_ms: 1.0,
            p95_ms: 2.0,
            runs: 5,
        }
    }

    /// The exit code, stdout and stderr of one finished gate run.
    fn finished(run: &(Vec<Measure>, Option<String>)) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = finish(&run.0, run.1.as_deref(), &mut out, &mut err);
        let text = |b| String::from_utf8(b).expect("utf-8");
        (code, text(out), text(err))
    }

    /// A bad config is found before the workload, the workload still runs, and the sync step
    /// does not; the run ends with exit 3, the rows on stdout and the error on stderr.
    #[test]
    fn r65016_a_missing_sync_config_keeps_the_workload_rows_and_exits_3() {
        let steps = RefCell::new(Vec::new());
        let run = gate_mode(
            || {
                steps.borrow_mut().push("config");
                Err("the config error".into())
            },
            || {
                steps.borrow_mut().push("workload");
                vec![row("cold_open")]
            },
            |_| {
                steps.borrow_mut().push("sync");
                Ok(())
            },
        );
        assert_eq!(*steps.borrow(), ["config", "workload"]);
        assert_eq!(
            run,
            (vec![row("cold_open")], Some("the config error".into()))
        );
        let (code, out, err) = finished(&run);
        assert_eq!(code, 3);
        assert_eq!(
            serde_json::from_str::<Vec<Measure>>(&out).expect("rows"),
            vec![row("cold_open")]
        );
        assert_eq!(err, "the config error\n");
    }

    /// A sync measurement that fails after a good config ends the same way.
    #[test]
    fn r65016_a_failed_sync_keeps_the_workload_rows_and_exits_3() {
        let run = gate_mode(
            || Ok(()),
            || vec![row("cold_open")],
            |_| Err("the sync error".into()),
        );
        assert_eq!(run, (vec![row("cold_open")], Some("the sync error".into())));
        let (code, out, err) = finished(&run);
        assert_eq!(code, 3);
        assert_eq!(
            serde_json::from_str::<Vec<Measure>>(&out).expect("rows"),
            vec![row("cold_open")]
        );
        assert_eq!(err, "the sync error\n");
    }

    #[test]
    fn r65016_a_good_run_appends_the_sync_rows_and_exits_0() {
        let run = gate_mode(
            || Ok(()),
            || vec![row("cold_open")],
            |rows| {
                rows.push(row("second"));
                Ok(())
            },
        );
        assert_eq!(run, (vec![row("cold_open"), row("second")], None));
        let (code, out, err) = finished(&run);
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(
            serde_json::from_str::<Vec<Measure>>(&out)
                .expect("rows")
                .len(),
            2
        );
    }

    /// The binary's gate arm checks the real config in the step that runs before the workload.
    #[test]
    fn r65016_the_gate_arm_checks_the_sync_config_first() {
        let src = include_str!("qa-perf.rs");
        let arm = &src[src.find("PerfMode::Gate =>").expect("the arm")..];
        let arm = &arm[..arm.find("PerfMode::Renderer10k =>").expect("its end")];
        // the module's name is split: another test reads this file from the renderer arm on
        let check = arm
            .find(concat!("sync", "_perf::check_config,"))
            .expect("the check");
        assert!(check < arm.find("run_workload()").expect("the workload"));
    }
}
