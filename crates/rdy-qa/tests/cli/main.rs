//! The `cli` area of the rdy-qa suite: one test binary (`cargo qa --only cli`, which also runs
//! `cli_extra`). Its other halves are `cli_extra` (`tests/cli_extra`, reported as `cli`) and the
//! independent `cli_more` area (`tests/cli_more`): the Windows gate runs them at once.
//! A module that other code names by path (`cli_rules`, `cli_sync`, `cli_hub_auth`,
//! `cli_hub_keys`, `cli_daemon_unix`) stays here.
//! One `mod` line per test file in this directory; a file without its line never runs
//! (`tlay1_` checks). Keep the list sorted.
mod cli;
mod cli_alts;
mod cli_asbuilt_release;
mod cli_clone;
mod cli_daemon_unix;
mod cli_export;
mod cli_hub_auth;
mod cli_hub_keys;
mod cli_log;
mod cli_mcp_http;
mod cli_plan_propose;
mod cli_publication_implicit;
mod cli_quarantine;
mod cli_query_language;
mod cli_refusal_recovery;
mod cli_repo_id;
mod cli_rule_config;
mod cli_rules;
mod cli_site_profiles;
mod cli_status_views;
mod cli_store_compact;
mod cli_sync;
mod cli_tag_relay;
mod cli_techdocs;
mod cli_vector_search;
mod dogfood061_plan;
