//! Landing tests: views, plans, merges, checks, reviews, signatures and tags, grouped into one test
//! binary (one module per former root file).

mod assessment_write;
mod check;
mod check_holder;
mod check_request_write;
mod dispute_store;
mod inbox;
mod land;
mod landed;
mod merge;
mod merge_conflicts;
mod merge_store;
mod move_prepare;
mod overlay_reader;
mod plan;
mod plan_delta;
mod plan_encoding_reach;
mod policy_landing;
mod reaffirm_landing;
mod replay_merge;
mod resolve;
mod reviews;
mod signature;
mod signing_read;
mod tags;
mod viewops;
mod views;
