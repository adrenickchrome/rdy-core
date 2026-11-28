//! The `proposal` area of the rdy-qa suite: one test binary (`cargo qa --only proposal`).
//! One `mod` line per test file in this directory; a file without its line never runs
//! (`tlay1_` checks). Keep the list sorted.
mod dogfood061_cards;
mod dogfood061_propose;
mod proposal_assessment;
mod proposal_coverage;
mod proposal_keys_batch;
mod proposal_pending;
mod proposal_plan;
mod proposal_summary_show;
