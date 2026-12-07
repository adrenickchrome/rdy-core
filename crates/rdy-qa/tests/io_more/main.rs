//! The `io_more` binary of the rdy-qa suite: the second half of the `io` area, which it reports
//! under (`cargo qa --only io` runs both). It holds whole modules of the old `io` binary, each
//! group of modules that name each other together, so the Windows gate can run the halves at
//! once.
//! One `mod` line per test file in this directory; a file without its line never runs
//! (`tlay1_` checks). Keep the list sorted.
mod io_asbuilt_publication;
mod io_check_fixture;
mod io_dark_figure;
mod io_dedup_spans;
mod io_dump_chain_surfaces;
mod io_dump_fixture;
mod io_dump_fixture_s11;
mod io_dump_fixture_s12;
mod io_dump_fixture_s13;
mod io_dump_fixture_s14;
mod io_dump_fixture_s15;
mod io_dump_fixture_s16;
mod io_dump_fixture_s17;
mod io_dump_fixture_s18;
mod io_feature_fixture;
mod io_follower_seed;
mod io_load_limit;
mod io_markdown_capture;
mod io_migration;
mod io_neighbor_plan_fixture;
mod io_partial_history_fixture;
mod io_reader;
mod io_redaction_load;
mod io_reduction_fixture;
mod io_snapshot_delta;
mod io_sync_fixture;
mod io_tree;
mod io_writer_import;
