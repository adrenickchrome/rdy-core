//! The `cli_extra` binary of the rdy-qa suite: the second half of the `cli` area, which it
//! reports under (`cargo qa --only cli` runs both). It holds whole modules of the old `cli`
//! binary, each group of modules that name each other together, so the Windows gate can run
//! the halves at once.
//! One `mod` line per test file in this directory; a file without its line never runs
//! (`tlay1_` checks). Keep the list sorted.
mod cli_asbuilt_reads;
mod cli_carried_warning;
mod cli_config;
mod cli_daemon;
mod cli_dump;
mod cli_editor;
mod cli_markdown_import;
mod cli_partial_history;
mod cli_plan;
mod cli_policy_verify;
mod cli_preview_docs;
mod cli_publication_check;
mod cli_publication_create;
mod cli_publication_isolation;
mod cli_publication_output;
mod cli_redaction;
mod cli_ref;
mod cli_search_filters;
mod cli_semantic;
mod cli_state;
mod cli_supporting;
mod cli_suspects;
mod cli_sync_baseline;
mod cli_tensions;
mod cli_wasm_checks;
mod dogfood061_pending;
