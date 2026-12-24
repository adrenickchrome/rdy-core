//! The test hygiene check as a program of its own, for the pull request job in ci.yml. It runs
//! `crates/rdy-qa/src/test_hygiene.rs`, which holds the rules, on the current directory, with
//! plain rustc and no cargo build: `rustc --edition 2024 scripts/ci/test_hygiene.rs`.
//!
//! Exit 0: nothing is refused. Exit 1: a line is refused. Exit 2: the changes could not be read.

// the program uses only a part of the module
#[allow(dead_code)]
#[path = "../../crates/rdy-qa/src/test_hygiene.rs"]
mod test_hygiene;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    match test_hygiene::run(Path::new(".")) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!(
                "test hygiene: could not read the changes ({e}); set {} to a base commit",
                test_hygiene::BASE_VAR
            );
            ExitCode::from(2)
        }
    }
}
