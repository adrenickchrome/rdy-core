//! The `cli_more` area of the rdy-qa suite: one test binary (`cargo qa --only cli_more`).
//! It holds the half of the old `cli` binary that the Windows gate packs beside it: the two
//! binaries run in the pool at once, so neither is the long chain. A module that other code
//! names by path (`cli_rules`, `cli_sync`, `cli_hub_auth`, `cli_hub_keys`, `cli_daemon_unix`)
//! stays in `cli`, and so does every module that another module here imports.
//! One `mod` line per test file in this directory; a file without its line never runs
//! (`tlay1_` checks). Keep the list sorted.
mod cli_blame;
mod cli_checks;
mod cli_config_file;
mod cli_config_native;
mod cli_coverage;
mod cli_daemon_build;
mod cli_diff;
mod cli_dispute;
mod cli_dump_chain;
mod cli_entities;
mod cli_export_single;
mod cli_hooks;
mod cli_hooks_native;
mod cli_hub_config;
mod cli_inbox;
mod cli_instruction_config;
mod cli_instruction_setup;
mod cli_instructions;
mod cli_intake;
mod cli_intents;
mod cli_keys;
mod cli_kungfu;
mod cli_mcp_tools;
mod cli_name_case;
mod cli_neighbors_plan;
mod cli_output;
mod cli_plan_group;
mod cli_proposal;
mod cli_publication_identity;
mod cli_publish;
mod cli_push_exit;
mod cli_query;
mod cli_query_language;
mod cli_relay;
mod cli_render_stream;
mod cli_render_stream_native;
mod cli_repo_links;
mod cli_search;
mod cli_show_landing;
mod cli_signing;
mod cli_signing_config;
mod cli_site;
mod cli_stream;
mod cli_sync_chain;
mod cli_trace;
mod cli_upgrade;
mod cli_views;
mod cli_writer_import;
mod dogfood061_content_pin;
