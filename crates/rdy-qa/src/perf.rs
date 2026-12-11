//! The perf-regression tier: a fixed workload, per-machine baselines, regression verdicts.
use crate::edit_loop::{brief_of, write_cited};
use crate::fixtures::{approver, land, write, writer};
use rdy_daemon::site::guard::{ScopeRef, SiteTarget};
use rdy_daemon::site::live::{LiveEvent, LiveSite, STREAM_QUEUE, Subscription};
use rdy_daemon::{
    Attempt, Client, Hello, IdleHold, PROTO_VERSION, Proto, RunDir, ServeOptions, ServeRun, Shared,
};
use rdy_engine::answer::AnswerRequest;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::brief::Coverage;
use rdy_engine::consequence::ConsequenceKind;
use rdy_engine::engine::write_typed;
use rdy_engine::pending::{CARD_DEFAULT_TOKENS, ItemKind, PendingQuery};
use rdy_engine::{DecisionInput, Materialized, Rdy, Scope, Session, WriteRequest, now_ms, testkit};
use rdy_model::{Block, BlockId, Hash, Justification, Op, Role};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Measure {
    pub op: String,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub runs: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Baseline {
    pub machine: String,
    pub ops: BTreeMap<String, Measure>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Verdict {
    pub op: String,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub baseline_ms: Option<f64>,
    pub delta_pct: Option<f64>,
    pub runs: usize,
    pub status: Status,
    pub pass: bool,
    pub spec_target: Option<String>,
}

/// What a perf run found for one op. Only `Pass` and `Recorded` count as a pass.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pass,
    Regressed,
    OverCeiling,
    Unbaselined,
    Recorded,
    NotCompared,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Regressed => "REGRESSED",
            Status::OverCeiling => "OVER CEILING",
            Status::Unbaselined => "UNBASELINED",
            Status::Recorded => "RECORDED",
            Status::NotCompared => "RECORDED, NOT COMPARED",
        }
    }

    pub fn passes(self) -> bool {
        matches!(self, Status::Pass | Status::Recorded)
    }
}

/// Whether a run checks the measures against a baseline or writes them as the new baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Compare,
    Record,
}

/// The spec's ceiling for `op` in ms, enforced on its p95 with or without a baseline. Exact op
/// names only: a `_50k` op has none, and an op whose target is reported (not enforced) has none.
pub fn spec_ceiling_ms(op: &str) -> Option<f64> {
    Some(match op {
        "tree_full" | "tree_full_memo" | "brief_doc" | "version_position" => 5.0,
        "view_materialize_cold" | "view_cold" => 50.0,
        "view_materialize_incremental" | "view_incremental" => 1.0,
        "render"
        | "cold_open"
        | "cold_open_lagging"
        | "daemon_cold_start"
        | "open_chosen_alts_100" => 2000.0,
        // SD1 Task 7 (D-RP6SM, D-918YB; D-ANNKF): the fixed p95 ceilings of the snapshot-delta
        // workloads. Planning budgets, never baseline-relative; a miss is a finding.
        "snapshot_delta_read_cold" => 250.0,
        "snapshot_delta_read_warm" => 5.0,
        "snapshot_delta_land" => 100.0,
        "snapshot_delta_upgrade_large" => 300_000.0,
        // The check-module rows (D-QVTJ9): fixed p95 ceilings chosen by judgement. Planning
        // budgets, never baseline-relative; a miss is a finding.
        "wasm_pack_load_8m" => 2000.0,
        "wasm_check_10k" => 10_000.0,
        "wasm_check_depth3_1k" => 10_000.0,
        "wasm_pending_counts_10k" => 2000.0,
        "wasm_pack_structural_12m" => 1000.0,
        // The vector rows (D-5BM47, D-Y1WEY, D-76Y9H): fixed p95 ceilings chosen by judgement.
        // Planning budgets, never baseline-relative; a miss is a finding.
        "brief_vector_neighbors" => 50.0,
        "write_vector_neighbors" => 50.0,
        "search_like" => 100.0,
        "search_relevance" => 100.0,
        _ => return None,
    })
}

/// The rule of a compared row (FW-PF3 D-PACK3): a targeted row regresses when its median is at
/// least this many times its baseline median. The paused rule has no margin by op class and no
/// absolute floor.
pub const REGRESSION_RATIO: f64 = 2.0;

/// What a perf row is measured against: a closed class per exact op name ([`target_class`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetClass {
    /// A spec target with an enforced ceiling on p95 ([`spec_ceiling_ms`]); compared at 2x.
    Ceiling,
    /// A stated spec target that is reported, not enforced; compared at 2x.
    Target,
    /// A fixed planning ceiling on p95 ([`spec_ceiling_ms`]) that needs no baseline row: the
    /// SD1 snapshot-delta rows (D-ANNKF), the check-module rows ([`WASM_OPS`]) and the vector rows
    /// ([`VECTOR_OPS`]). A row over its ceiling is `OverCeiling`; within it, it
    /// passes with no baseline and never regresses against one.
    FixedCeiling,
    /// A proposed target (ledger F4), not a spec target: reported, never failed.
    Proposed,
    /// No spec target: reported, never failed (D-PACK3).
    NoTarget,
}

impl TargetClass {
    /// Whether a row of this class is reported only: recorded on the bench, whatever its baseline.
    pub fn informational(self) -> bool {
        matches!(self, TargetClass::Proposed | TargetClass::NoTarget)
    }
}

/// The class of `op`, by its exact name; a `_50k` name takes its typical op's class, without a
/// ceiling. None for a name the workloads do not measure: it gets no class from a prefix, and
/// [`compare`] treats it as a targeted row.
pub fn target_class(op: &str) -> Option<TargetClass> {
    if op.starts_with("query_") && op.ends_with(LARGE_SUFFIX) {
        return None;
    }
    let (base, large) = match op.strip_suffix(LARGE_SUFFIX) {
        Some(b) => (b, true),
        None => (op, false),
    };
    let class = match base {
        "tree_full"
        | "tree_full_memo"
        | "brief_doc"
        | "version_position"
        | "view_materialize_cold"
        | "view_cold"
        | "view_materialize_incremental"
        | "view_incremental"
        | "render"
        | "cold_open"
        | "cold_open_lagging"
        | "daemon_cold_start"
        | "open_chosen_alts_100" => TargetClass::Ceiling,
        "write_single"
        | "write_briefed"
        | "write_consequences"
        | "write_expired_intents_1k"
        | "write_settled_alts_1k"
        | "propose_chosen_alts_100"
        | "daemon_write_single"
        | "brief_expired_intents_1k"
        | "context"
        | "impact"
        | "resolve_path"
        | "version_position_cached"
        | "view_materialize_after_rebase"
        | "exclude_cold"
        | "land_rebase_50"
        | "brief_inflight_50"
        | "entity_search"
        | "search_coverage_sort"
        | "coverage_carry"
        | "coverage_carry_hub"
        | "context_inflight_1k"
        | "impact_inflight_1k"
        | "context_view_1k"
        | "impact_view_1k"
        | "inflight_carry"
        | "tension_on_change_1k"
        | "tension_value_1k"
        | "tension_drift_1k"
        | "tension_on_change_delete_1k"
        | "tension_on_change_view_op_1k"
        | "review_submit_1k"
        | "review_submit_nolease_1k"
        | "inbox_fetch_200_1k"
        | "history_100"
        | "last_changes_doc"
        | "log_page_20"
        | "refuse_import_20mb_scalar"
        | "refuse_check_20mb_scalar"
        | "refuse_import_symlink"
        | "blob_forged_manifest_refuse"
        | "figure_forged_manifest_refuse"
        | "pack_resolve_1000_areas"
        | "areas_lookup_100k_globs"
        | "areas_lookup_pathological"
        | "pack_resolve_2000_types"
        | "daemon_read_during_big_write"
        | "daemon_mcp_overview"
        | "mcp_stdio_overview"
        | "mcp_stdio_write_max_ops"
        | "mcp_stdio_oversized_line"
        | "diff_since"
        | "site_versions_page"
        | "site_versions_page_warm"
        | "render_profile"
        | "render_stream_site"
        | "render_stream_markdown"
        | "render_stream_techdocs"
        | "render_one_page"
        | "render_dense"
        | "site_build_live_dense" => TargetClass::Target,
        "site_event_after_land" | "site_event_after_view_write" | "site_get_page" => {
            TargetClass::Proposed
        }
        "query_step_cap" | "query_row_cap" => TargetClass::Proposed,
        "query_top_implementers_100k"
        | "query_planned_decision_keys_100k"
        | "query_reference_paths_100k" => TargetClass::NoTarget,
        "snapshot_delta_read_cold"
        | "snapshot_delta_read_warm"
        | "snapshot_delta_land"
        | "snapshot_delta_upgrade_large"
        | "wasm_pack_load_8m"
        | "wasm_check_10k"
        | "wasm_check_depth3_1k"
        | "wasm_pending_counts_10k"
        | "wasm_pack_structural_12m"
        | "brief_vector_neighbors"
        | "write_vector_neighbors"
        | "search_like"
        | "search_relevance" => TargetClass::FixedCeiling,
        "write_batch_200"
        | "pending"
        | "answer_later"
        | "propose_land_500_flat"
        | "search_literal"
        | "include_200"
        | "view_consequences_200"
        | "landing_consequences"
        | "view_ls_50"
        | "dump"
        | "load"
        | "dump_increment"
        | "load_chain"
        | "load_chain_stop"
        | "redaction_report"
        | "redaction_land"
        | "redaction_open"
        | "redaction_dump"
        | "export_md"
        | "export_html"
        | "export_pdf"
        | "export_import"
        | "clone"
        | "publication_resolve"
        | "publication_diff"
        | "export_profile_md"
        | "export_profile_html"
        | "export_profile_pdf"
        | "plan_read"
        | "plan_answer_300"
        | "plan_seal"
        | "reaffirm_300"
        | "reflects_suspects"
        | "publication_manifest"
        | "signature_check"
        | "signature_check_sk"
        | "signature_lookup"
        | "lexicon_build"
        | "suggestions_after_write"
        | "coverage_all"
        | "coverage_report_cold"
        | "inflight_build_1k"
        | "coord_build_1k"
        | "tension_carry_1k"
        | "tension_log_close_50_1k"
        | "tensions_full_1k"
        | "tensions_canon"
        | "tensions_canon_drift"
        | "tensions_canon_drift_deep"
        | "review_requests_all_1k"
        | "review_next_1k"
        | "review_submit_lookup_1k"
        | "review_requests_sparse_area"
        | "review_accept_1k"
        | "inbox_in_flight_1k"
        | "inbox_ack_1k"
        | "gate_tensions_1k"
        | "mcp_params_9mib"
        | "mcp_write_9mib"
        | "render_cold"
        | "site_build_live"
        | "site_fanout_32"
        | "site_profile_build"
        | "site_profile_review"
        | "site_profile_menu"
        | "site_profile_get_page"
        | "site_profile_event_after_land"
        | "new_doc_single"
        | "daemon_write_8_clients"
        | "invariants_check_all"
        | "code_index_build"
        | "brief_code"
        | "wc_project_typical"
        | "wc_plan_one_doc"
        | "log_full"
        | "check_rules_change"
        | "check_rules_propose"
        | "check_request_case"
        | "check_queue"
        | "m3a_replay_1"
        | "m3a_replay_100"
        | "m3a_replay_1000"
        | "m3a_landing_ties_1000"
        | "m3a_landing_ties_10000"
        | "m3a_read_only_reindex_1000"
        | "m3a_read_only_reindex_10000"
        | "m3a_upgrade_backup_1000"
        | "m3a_upgrade_backup_10000"
        | "m3_readiness"
        | "m3_answer_relay"
        | "m3_policy_land"
        | "m3_compact"
        | "publication_check"
        | "render_diagrams_10k"
        | "sync_push_500mb"
        | "sync_pull_full_history_500mb"
        | "sync_pull_one_landing"
        | "sync_pull_no_change" => TargetClass::NoTarget,
        _ => return None,
    };
    Some(if large && class == TargetClass::Ceiling {
        TargetClass::Target
    } else {
        class
    })
}

/// The suffix of a read target that is measured cold, so its spec figure (a warm read) is
/// reported but not enforced.
const COLD_READ_NOTE: &str = " (reported, not enforced: measured cold)";

/// The note a `_50k` op carries: its budget is the typical tier's, applied at 50k blocks.
const LARGE_TIER_NOTE: &str = " (large tier: budget at 50k, DECISIONS-rdy-m2 §7)";

fn spec_target(op: &str) -> Option<String> {
    let (base, large) = match op.strip_suffix("_50k") {
        Some(b) => (b, true),
        None => (op, false),
    };
    let target = match base {
        "diff_since" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): the block and word diff since the tier's tag (render builds it)"
        }
        "site_versions_page" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): the live versions page with every open view and proposal counted, cold"
        }
        "site_versions_page_warm" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): the versions page after one view commit, one view recounted"
        }
        "write_batch_200" => {
            "no spec target: one write of 200 creates, one durable flush (recorded; the < 5 ms write budget is for one op)"
        }
        "pending" => {
            "no spec target: the needs-you queue with every open proposal carded (reported)"
        }
        "answer_later" => "no spec target: one relayed snooze, one ANSWER record (reported)",
        "propose_land_500_flat" => {
            "no spec target: one write of 500 docs and its landing (recorded; the < 5 ms write budget is for one op)"
        }
        // before the write rule below: the vector receipt row times no durable write
        "brief_vector_neighbors" => {
            "fixed ceiling < 50 ms p95 (D-5BM47): the briefing of a doc of 20 covered content blocks, each scored against 10,000 claims on a new snapshot, two rows each, each neighbor once"
        }
        "write_vector_neighbors" => {
            "fixed ceiling < 50 ms p95 (D-Y1WEY): the vector rows of ten created claims on the state the write produced, three rows each; the weights and the advice, not the durable write"
        }
        "search_like" => {
            "fixed ceiling < 100 ms p95 (D-76Y9H): like search of one claim over 10,000 claims on a new snapshot, with its words and its link"
        }
        "search_relevance" => {
            "fixed ceiling < 100 ms p95 (D-76Y9H): sort relevance over the 1,000 claims that hold a query word, among 10,000, on a new snapshot"
        }
        "query_step_cap" => {
            "proposed < 10,000 ms p95: exactly 4,000,000 successful query steps, 250,000 intermediate rows, final serialization; five fresh contexts"
        }
        "query_row_cap" => {
            "proposed < 5,000 ms p95: exactly 250,000 query rows with final serialization, no transport token cut; five fresh contexts"
        }
        "query_top_implementers_100k" => {
            "no spec target: top implementers query over 100,000 blocks (reported)"
        }
        "query_planned_decision_keys_100k" => {
            "no spec target: planned decision keys query over 100,000 blocks (reported)"
        }
        "query_reference_paths_100k" => {
            "no spec target: reference paths query over 100,000 blocks (reported)"
        }
        o if (o.starts_with("write") && !o.starts_with("write_batch_"))
            || (o.starts_with("propose") && !o.starts_with("propose_land_")) =>
        {
            "< 5 ms p95 on Linux NVMe; one durable flush + < 1 ms on macOS (spec 11, restated per hardware class)"
        }
        "brief_doc" => "< 5 ms p95 at 10k with the view's graph carried (the read budget, spec 11)",
        "open_chosen_alts_100" => {
            "< 2 s (the cold-open budget, spec 11): open with 100 chosen alternative sets whose winner views wrote 50 changes each after the set was created"
        }
        "brief_expired_intents_1k" => {
            "< 5 ms p95 (the read budget, spec 11): a briefing with 1,000 expired intents and 5 open ones in the project"
        }
        "context" | "impact" | "resolve_path" => {
            return Some(format!(
                "< 5 ms p95 (spec 11){COLD_READ_NOTE}{}",
                if large { LARGE_TIER_NOTE } else { "" }
            ));
        }
        "version_position" | "tree_full" => "< 5 ms p95 (spec 11)",
        "version_position_cached" => "< 10 us p95 on the isolated Linux bench (vpos1)",
        "tree_full_memo" => {
            "< 5 ms p95 at 1k folders / 10k docs, memoised per canon head (M2 spec 15.1)"
        }
        "search_literal" => {
            "no spec target: a full scan of block text, first page (recorded for FW-PR1; semantic search is M5)"
        }
        // the two sync rows (D-3PNRK): reported, never a ceiling or a baseline row
        "sync_push_500mb" => {
            return Some(format!(
                "recorded: the real CLI pushes the canon history of a generated 500 MB log to an empty loopback hub, zstd put bodies, five cold runs (reported; no ceiling). {}",
                crate::sync_perf::PUSH_TARGET
            ));
        }
        "sync_pull_full_history_500mb" => {
            "recorded: the real CLI clones the same history by URL from a loopback hub into an absent directory, no base and no held history, with fsck, five cold runs (reported; no ceiling)"
        }
        "sync_pull_one_landing" => {
            "recorded, no spec target: one pull through the library (transports, open, pull, close) of the frozen full dump of the sync rows from a loopback hub, after one new landing on the hub (reported; no ceiling)"
        }
        "sync_pull_no_change" => {
            "recorded, no spec target: the same pull with nothing new on the hub (reported; no ceiling)"
        }
        "view_materialize_cold" => "< 50 ms cold (M2 spec 15.1)",
        "view_materialize_incremental" => "< 1 ms incremental (M2 spec 15.1)",
        "view_materialize_after_rebase" => {
            "< 50 ms cold, an unpinned view after the tier's landings rebased it (M2 spec 15.1)"
        }
        "include_200" => {
            "no spec target: 200 changes included into a fresh view, store write included (M2 spec 15.1 gives no figure for a bulk include; the < 50 ms cold materialization figure is context only)"
        }
        "exclude_cold" => {
            "< 50 ms: one exclude from a 200-change view, then the read that rebuilds it (M2 spec 15.1: exclude counts as cold)"
        }
        "view_cold" => "< 50 ms cold, a fresh 200-change view (M2 spec 15.1)",
        "view_incremental" => {
            "< 1 ms incremental: the read of a 200-change view right after one write seeded it (M2 spec 15.1)"
        }
        "land_rebase_50" => {
            "< 100 ms p95, one landing with 50 non-empty unpinned views rebasing, 5 of them on the landed blocks (M2 spec 15.1)"
        }
        "brief_inflight_50" => {
            "< 5 ms p95 at 10k with 50 live views (the read budget, spec 11; amendment §4.5 item 1)"
        }
        "view_consequences_200" => {
            "no spec target: the consequences of a 200-change include, on the read pool (recorded for M2c3; read against the < 50 ms cold figure)"
        }
        "landing_consequences" => {
            "no spec target: a proposal's consequences for canon, on the read pool (recorded for M2c3)"
        }
        "view_ls_50" => {
            "no spec target: view_list(all) over 50 open views plus the closed ones, cold (recorded for M2c)"
        }
        "dump" => "no spec target: the whole project as one dump stream (reported)",
        "load" => "no spec target: rebuild from a dump, with the index build and fsck (reported)",
        "redaction_report" => "no spec target: the complete redaction report (reported)",
        "redaction_land" => {
            "no spec target: approved removal through durable completion (reported)"
        }
        "redaction_open" => "no spec target: open a store after content removal (reported)",
        "redaction_dump" => "no spec target: dump with removed payload records (reported)",
        "dump_increment" => {
            "no spec target: export 100 sealed batches after a full dump (reported)"
        }
        "load_chain" => {
            "no spec target: validate and load a full dump and two increments (reported)"
        }
        "load_chain_stop" => {
            "no spec target: load a chain before removal with carried records (reported)"
        }
        "export_md" => "no spec target: the scope printed as md, written whole (reported)",
        "export_html" => "no spec target: the scope printed as html, written whole (reported)",
        "export_pdf" => "no spec target: the scope laid out and written as PDF (reported)",
        "clone" => {
            "no spec target: a clone of this project, with the index build, the origin and fsck (reported)"
        }
        "publication_resolve" => {
            "no spec target: resolve a profile and check its references (reported)"
        }
        "publication_diff" => "no spec target: compare two resolved selections (reported)",
        "render_profile" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): build and write a selected static site"
        }
        "export_profile_md" => "no spec target: print selected docs as Markdown (reported)",
        "export_profile_html" => "no spec target: print selected docs as HTML (reported)",
        "export_profile_pdf" => "no spec target: print selected docs as PDF (reported)",
        "plan_read" => {
            "recorded, no spec target: a complete view change plan, with its candidates and code evidence"
        }
        "plan_answer_300" => {
            "recorded, no spec target: one durable call recording 300 confirm answers"
        }
        "plan_seal" => {
            "recorded, no spec target: one approved landing with its bound plan and seal"
        }
        "reaffirm_300" => {
            "recorded, no spec target: one bulk write of 300 re-affirmations, durable flush included"
        }
        "reflects_suspects" => {
            "recorded, no spec target: suspect details for 300 reflects blocks against the linked checkout"
        }
        "publication_manifest" => "no spec target: hash a publication manifest (reported)",
        "render_dense" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): the full render of the dense fixture, many accepted decisions reaching each block"
        }
        "site_build_live_dense" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): the live site's full build of the dense fixture"
        }
        "render_stream_site" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): render a site from a tag stream"
        }
        "render_stream_markdown" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): render Markdown from a tag stream"
        }
        "render_stream_techdocs" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): render TechDocs from a tag stream"
        }
        "render_one_page" => {
            "no spec figure; compared at 2x the class baseline (D-PACK3): render one publication page"
        }
        "signature_check" => {
            "no spec target: one stored ssh-ed25519 signature checked offline against its landing, trust input parsed beforehand (reported; no ceiling)"
        }
        "signature_check_sk" => {
            "no spec target: one stored sk-ssh-ed25519 signature checked offline against its landing, trust input parsed beforehand, no hardware touch (reported; no ceiling)"
        }
        "signature_lookup" => {
            "no spec target: 100 signatures of one subject read through the derived table (reported; no ceiling)"
        }
        "lexicon_build" => {
            "no spec target: a cold build of the entity lexicon over a 10k view (recorded for FW-EN1)"
        }
        "entity_search" => {
            "< 5 ms p95 (a read, spec 11): an entity search with its fact sheet, first page"
        }
        "search_coverage_sort" => {
            "< 5 ms p95 (the read budget, reference/performance tb-XBXR4): search_literal's query with sort: coverage, first page"
        }
        "suggestions_after_write" => {
            "no spec target: the suggestions of a one-claim write over a carried lexicon (recorded for FW-EN3; they ride on every write response)"
        }
        "coverage_all" => {
            "no spec target: the cold coverage issues over a 10k view, every dimension (recorded for FW-PF2 D-V3JSY; rdy coverage, rdy status)"
        }
        "coverage_carry" => {
            "< 5 ms p95: a write reply's coverage change after one write: the carry, the scores before and after, the touched page's rollups (FW-PF2; reference/performance tb-XBXR4 read budget)"
        }
        "coverage_carry_hub" => {
            "< 5 ms p95: a write reply's coverage change after a body edit of a term 2,000 claims describe: the carry, the scores before and after, the touched page's rollups (FW-PF2; reference/performance tb-XBXR4 read budget; final review I1)"
        }
        "coverage_report_cold" => {
            "no spec target: the cold coverage report over a 10k view, recorded (FW-PF2; rdy coverage)"
        }
        "context_inflight_1k" | "impact_inflight_1k" | "context_view_1k" | "impact_view_1k" => {
            "< 5 ms p95 with 1k in-flight changes (spec 15.1; the overlays must not regress them)"
        }
        "inflight_build_1k" | "coord_build_1k" => {
            "no spec target: the in-flight state's (coordination graph's) cold build, once per published state (recorded for M2d1)"
        }
        "inflight_carry" => "< 1 ms incremental (spec 15.1, view materialization)",
        "tension_carry_1k" => {
            "recorded, no spec target: one write that carries the tension set and logs its moves in its batch (plan M2e2, founder decision C)"
        }
        "tension_log_close_50_1k" => {
            "recorded, no spec target: a view close that resolves 50 tensions, logged as one record (plan M2e2)"
        }
        "tension_on_change_1k" => {
            "< 10 ms p95 with 1k in-flight changes (M2 spec 15.1: on_change and tension detection, included in the write response)"
        }
        "tension_value_1k" | "tension_drift_1k" => {
            "< 10 ms p95: the tension delta and on_change report of one write, the part tension detection adds to the write reply, with 1k in-flight changes (reference/performance tb-XBXR4)"
        }
        "tension_on_change_delete_1k" => {
            "< 10 ms p95 with 1k in-flight changes (M2 spec 15.1: on_change, included in the response); a delete never carries, so this is the in-flight build plus a diff that skips the shared canon part"
        }
        "tension_on_change_view_op_1k" => {
            "< 10 ms p95 with 1k in-flight changes (M2 spec 15.1: on_change, included in the response); the view op's write carries the set (plan M2e2), so this is a diff that skips the structure the two sets share"
        }
        "tensions_full_1k" => {
            "no spec target: the cold build of every tension at 1k in-flight changes, once per landing or structural update (recorded for M2d2)"
        }
        "tensions_canon_drift" => {
            "no spec target: the canon-scope build of the tensions over landed prose that shares phrases, half of it edited in a later landing, once per landing (restatement drift's canon form, the D-SES4J budget check; compare with tensions_canon)"
        }
        "tensions_canon" => {
            "no spec target: the canon-scope build of the tensions (FW-CH6), once per landing; recorded for Coverage and confidence"
        }
        "tensions_canon_drift_deep" => {
            "no spec target: the canon-scope build of the tensions after one more edit landing of prose 50 edit landings deep, the version steps kept across builds, once per landing (restatement drift's canon form against history, final review I2; the D-SES4J budget check: compare with tensions_canon_drift)"
        }
        "review_requests_all_1k" => {
            "recorded, no spec target: every review request at 1k in-flight changes, cold (the worst case of a queue scan; plan M2e1)"
        }
        "review_next_1k" => {
            "recorded, no spec target: the first rdy_review_next on a state at 1k in-flight changes, its case file and hash included (plan M2e1)"
        }
        "review_submit_1k" => {
            "< 10 ms p95 with 1k in-flight changes (proposed: the tension-detection budget of M2 spec 15.1, applied to a verdict, carry and settle included)"
        }
        "review_submit_nolease_1k" => {
            "< 10 ms p95 with 1k in-flight changes (the review_submit_1k target, task-7 ruling): the writer part of a lease-less rdy_review_submit as the daemon runs it, the request found on a read outside the timer"
        }
        "review_submit_lookup_1k" => {
            "recorded, no spec target: the read-side lookup of a lease-less rdy_review_submit at 1k in-flight changes (the queue walk the daemon runs outside the writer; plan M2e1)"
        }
        "review_requests_sparse_area" => {
            "recorded, no spec target: every review request when in-flight changes edit an area of fewer than 20 blocks (the area rule's walk over every doc; final review M5)"
        }
        "review_accept_1k" => {
            "recorded, no spec target: a person's acceptance of one advised tension of a proposal at 1k in-flight changes, carry and settle included (plan M2e1)"
        }
        "inbox_fetch_200_1k" => {
            "< 5 ms p95 (M2 spec 15.1: inbox fetch, 200 entries), at 1k in-flight changes"
        }
        "inbox_in_flight_1k" => {
            "recorded, no spec target: one run's in-flight changes, their blocks, citations, views and areas at 1k in-flight changes (plan M2e2)"
        }
        "inbox_ack_1k" => {
            "recorded, no spec target: one inbox ack, a ref write with its fsync (plan M2e2)"
        }
        "gate_tensions_1k" => {
            "recorded: the land message's tension check on a built set (inside the landing budget, M2 spec 15.1)"
        }
        "mcp_params_9mib" => {
            "no spec target: parse_params::<WriteParams> alone on one ~9 MiB rdy_write call (recorded; the comparator for mcp_write_9mib)"
        }
        "mcp_write_9mib" => {
            "no spec target: one rdy_write of 2,002 ops (~9 MiB) through the MCP parameter path, consequences included (recorded; intake: the &Value parse and the deep clone of ops cost about +30 ms per 9 MiB)"
        }
        "render" => "< 2 s full render at 100k (spec 11)",
        "render_cold" => {
            "no spec target: the full render of canon on a fresh handle (canon read outside the timer), the canon tension read of the disagreements page included (FW-SW2); compare with render, whose state keeps that read across runs"
        }
        "site_build_live" => {
            "no spec target: the live site's full build (recorded; compare with render)"
        }
        // the large tier states its own text: the budget is the typical tier's, at 50k blocks
        "site_event_after_land" | "site_event_after_view_write" if large => {
            return Some(
                "< 1 s p95, the 10k-block budget applied at 50k blocks (proposed, ledger F4; reported until the founder rules)"
                    .to_string(),
            );
        }
        "site_event_after_land" | "site_event_after_view_write" => {
            "< 1 s p95 at 10k blocks (proposed, ledger F4; reported until the founder rules)"
        }
        "site_fanout_32" => "no spec target: the fan-out to 32 open pages (recorded)",
        "site_profile_build" => {
            "no spec target: build a stored public profile of canon live, check and page bytes included (reported)"
        }
        "site_profile_review" => {
            "no spec target: build a proposal's profile with a changed selection and body, old and new selected sides compared (reported)"
        }
        "site_profile_menu" => {
            "no spec target: build the versions page seen from a proposal and a profile, profile rows and cached source counts included (reported)"
        }
        "site_profile_get_page" => "no spec target: GET a warm profile-only page (reported)",
        "site_profile_event_after_land" => {
            "no spec target: from the return of a landing through the writer to the profile page's reload event (reported)"
        }
        "site_get_page" => "< 5 ms p95 (proposed, ledger F4; reported)",
        "cold_open" => "< 2 s at 100k (spec 11)",
        "cold_open_lagging" => "< 2 s at 100k, index catch-up included (M2 spec 15.1)",
        "new_doc_single" => "in-process comparator for daemon_write_single (no spec target)",
        "daemon_write_single" => {
            "< 5 ms p95 on Linux NVMe; one durable flush plus < 1 ms on macOS (DECISIONS-rdy-m2 §1 Q1)"
        }
        "daemon_cold_start" => "< 2 s at 100k (M2 spec 15.1)",
        "daemon_write_8_clients" => {
            "recorded, no spec target: one rdy_write through the daemon while seven other MCP clients write (the write target of M2 spec 15.1 is for one writer; compare with daemon_write_single)"
        }
        "invariants_check_all" => {
            "recorded, no spec target: the invariant checker over canon and every open view (D-XH24M)"
        }
        "code_index_build" => {
            "a full rebuild in seconds (FW-C6): 2,000 commits, 400 files; recorded, no spec budget"
        }
        "brief_code" => {
            "recorded, no spec budget: one git rev-parse per call plus a briefing over the file's anchors (warm index)"
        }
        "wc_project_typical" => {
            "recorded, no spec budget (M2f-a): the working copy: canon projected as files, whole tree"
        }
        "wc_plan_one_doc" => {
            "recorded, no spec budget (M2f-a): the working copy: one staged doc file planned for commit"
        }
        "history_100" | "last_changes_doc" | "log_page_20" => "< 5 ms p95 (reads, spec 11)",
        "log_full" => "recorded: 2000 landings, no spec target",
        // bounds the functional tests used to assert by the clock, moved here (a wall-clock bound
        // in a functional gate fails on a loaded machine, not on a defect); each keeps its figure
        "refuse_import_20mb_scalar" => {
            "< 5 s: an export with a 20 MB scalar refused by import (the old io bound)"
        }
        "refuse_check_20mb_scalar" => {
            "< 5 s: the same export reported by rdy check (the old io bound)"
        }
        "refuse_import_symlink" => {
            "< 5 s: an export with a symlink loop refused by import (the old io_tree bound)"
        }
        "blob_forged_manifest_refuse" => {
            "< 2 s: has_blob and get_blob of a forged 30,000-chunk manifest (the old store blob1 bound)"
        }
        "figure_forged_manifest_refuse" => {
            "< 2 s: a figure write naming a forged 30,000-chunk manifest refused (the old store blob1 bound)"
        }
        "pack_resolve_1000_areas" => {
            "< 2 s: 1,000 areas of 100 globs added and resolved (the old qapack1 bound)"
        }
        "areas_lookup_100k_globs" => {
            "< 500 ms: one path against 100k globs (the old qapack1 bound)"
        }
        "areas_lookup_pathological" => {
            "< 500 ms: 100 lookups of a 64-segment path against 60 `**` and 50 `*?` (the old qapack1 bound)"
        }
        "pack_resolve_2000_types" => {
            "< 2 s: a pack of 2,000 block types added and resolved (the old schema bound)"
        }
        "daemon_read_during_big_write" => {
            "< 50 ms: the worst status read on another connection while a write of the most ops one write takes runs (the old conc1 bound)"
        }
        "daemon_mcp_overview" => {
            "< 5 ms p95 (the read budget, spec 11): rdy_overview over an mcp connection to the daemon"
        }
        "mcp_stdio_overview" => {
            "< 2 s per call: rdy_overview over `rdy mcp --no-daemon` (the old mcp and mcp_pool bound)"
        }
        "mcp_stdio_write_max_ops" => {
            "< 5 s: the largest allowed write (5,000 ops) over `rdy mcp --no-daemon` (the old mcp2 bound)"
        }
        "mcp_stdio_oversized_line" => {
            "< 10 s: a 17 MiB request line sent and refused over `rdy mcp --no-daemon` (the old mcp2 bound)"
        }
        "check_rules_change" => {
            "no spec target: a write of one claim with 20 one-link neighbours under 16 pack rules over a 10k project, its report and on_change checks included (reported; no ceiling)"
        }
        "check_rules_propose" => {
            "no spec target: propose a 100-block change set of a 10k project, one full scan of 16 pack rules (reported; no ceiling)"
        }
        "check_request_case" => {
            "no spec target: one meaning_preservation case of 20 editorial blocks and its durable request (reported; no ceiling)"
        }
        "check_queue" => {
            "no spec target: list the open requests and claim the one eligible independent request among 1,000 durable requests, 500 answered (reported; no ceiling)"
        }
        "m3_readiness" => {
            "no spec target: propose a 40-claim stable change, its readiness, stored assessment and card included (reported; no ceiling)"
        }
        "m3_answer_relay" => {
            "no spec target: a relayed approval of a shown ready card through the answer path, durable landing included (reported; no ceiling)"
        }
        "m3_policy_land" => {
            "no spec target: an agent's landing of one ready version that one whole-version policy rule accepts, durable landing included (reported; no ceiling)"
        }
        "m3_compact" => {
            "no spec target: compact a copy whose log holds one removed 64 KiB blob (reported; no ceiling)"
        }
        "publication_check" => {
            "no spec target: check a public profile of 20 selected docs with visible refs and hidden links outside it (reported; no ceiling)"
        }
        "m3a_replay_1" | "m3a_replay_100" | "m3a_replay_1000" => {
            "recorded, no spec target: replay of N source changes (one update each, half with a diverged target) into an owned view (D-EHC2C); reported, never enforced"
        }
        "m3a_landing_ties_1000" | "m3a_landing_ties_10000" => {
            "recorded, no spec target: the landing of a view whose appended block ties with a landed one, re-keying its own block, under a parent of N blocks (D-TX3KH)"
        }
        "m3a_read_only_reindex_1000" | "m3a_read_only_reindex_10000" => {
            "recorded, no spec target: the read-only open of a store of N blocks with no derived index, the private index built from the log (D-WWAK7)"
        }
        "m3a_upgrade_backup_1000" | "m3a_upgrade_backup_10000" => {
            "recorded, no spec target: a store upgrade of N blocks with one metadata step: backup, batch, reindex, full fsck and the FORMAT mirror (D-WWAK7)"
        }
        "snapshot_delta_read_cold" => {
            "fixed ceiling < 250 ms p95 (D-ANNKF): 10,000 blocks, 1,000 deltas, ten set entries per non-root delta; empty map cache; the fold and the returned map"
        }
        "snapshot_delta_read_warm" => {
            "fixed ceiling < 5 ms p95 (D-ANNKF): the same history, populated cache; the returned map"
        }
        "snapshot_delta_land" => {
            "fixed ceiling < 100 ms p95 (D-ANNKF): a 10,000-block current map, ten sets and two drops; the prepared landing, its append and the durable acknowledgement"
        }
        "snapshot_delta_upgrade_large" => {
            "fixed ceiling < 300,000 ms p95 (D-ANNKF): 10,000 legacy landings of 10,000 entries, one changed entry per later landing; backup, append, reindex, full check and mirrors"
        }
        "wasm_pack_load_8m" => {
            "fixed ceiling < 2,000 ms p95 (D-QVTJ9): resolve, decode, validate and eagerly compile eight distinct 1 MiB modules, 8 MiB in all, with a cold compiler"
        }
        "wasm_check_10k" => {
            "fixed ceiling < 10,000 ms p95 (D-QVTJ9): one module rule over 10,000 claims of 1 KiB at depth 1, each body read; an input and an instance for every block"
        }
        "wasm_check_depth3_1k" => {
            "fixed ceiling < 10,000 ms p95 (D-QVTJ9): one module rule over 1,000 claims of the perf tree at depth 3; an input and an instance for every block"
        }
        "wasm_pending_counts_10k" => {
            "fixed ceiling < 2,000 ms p95 (D-QVTJ9): the second pending-counts read on a new snapshot, one module rule and one open proposal over 10,000 claims; no module runs"
        }
        "wasm_pack_structural_12m" => {
            "fixed ceiling < 1,000 ms p95 (D-QVTJ9): read, parse, resolve and decode a 12 MiB pack file of 8 MiB of modules through the structural read; no module compiles"
        }
        _ => return None,
    };
    Some(if large {
        format!("{target}{LARGE_TIER_NOTE}")
    } else {
        target.to_string()
    })
}

/// The ops that end in a durable flush, so their medians move with the disk. The paused rule
/// (FW-PF3) compares them like every other op; the class is kept for the reports that name it.
pub fn fsync_bound(op: &str) -> bool {
    // the vector receipt row times the advice on the produced state, not the write
    (op.starts_with("write") && op != "write_vector_neighbors")
        || op.starts_with("propose")
        || op.starts_with("new_doc")
        || op.starts_with("daemon_write")
        || op.starts_with("include_")
        || op.starts_with("exclude_")
        || op.starts_with("land_rebase")
        || op.starts_with("mcp_write")
        || op.starts_with("plan_answer")
        || op.starts_with("plan_seal")
        || op.starts_with("reaffirm_")
        || op.starts_with("m3a_replay_")
        || op.starts_with("m3a_landing_")
        || op.starts_with("m3a_upgrade_")
}

/// The verdicts of one run. The spec ceiling is checked first in every mode. In `Record` mode,
/// and for an informational op ([`TargetClass::informational`]) in any mode, the rest is
/// `Recorded`, with the baseline and its delta shown when the class baseline holds the op. In
/// `Compare` mode a targeted op (or an op with no class) in the baseline is `Regressed` at a median
/// of [`REGRESSION_RATIO`] times its baseline or more, else `Pass`; one not in it is
/// `Unbaselined`, which fails. A [`TargetClass::FixedCeiling`] op within its ceiling is `Pass`
/// with or without a baseline row, and never `Regressed`.
pub fn compare(baseline: Option<&Baseline>, measured: &[Measure], mode: Mode) -> Vec<Verdict> {
    measured
        .iter()
        .map(|m| {
            let base = baseline.and_then(|b| b.ops.get(&m.op)).map(|b| b.median_ms);
            let informational = target_class(&m.op).is_some_and(TargetClass::informational);
            let status = if over_ceiling(m) {
                Status::OverCeiling
            } else if mode == Mode::Record || informational {
                Status::Recorded
            } else if target_class(&m.op) == Some(TargetClass::FixedCeiling) {
                // within its fixed ceiling: a pass whether or not a baseline row exists
                Status::Pass
            } else {
                match base {
                    None => Status::Unbaselined,
                    Some(b) if m.median_ms >= REGRESSION_RATIO * b => Status::Regressed,
                    Some(_) => Status::Pass,
                }
            };
            verdict(m, base, status)
        })
        .collect()
}

/// The verdicts of a run on a machine class with no baseline: nothing was compared, so nothing
/// passes. An op over its spec ceiling is still named as such.
pub fn not_compared(measured: &[Measure]) -> Vec<Verdict> {
    measured
        .iter()
        .map(|m| {
            let status = if over_ceiling(m) {
                Status::OverCeiling
            } else {
                Status::NotCompared
            };
            verdict(m, None, status)
        })
        .collect()
}

/// The report note for a run on machine class `machine`, which has no baseline. Perf compares
/// only on a class the baseline holds, so the note says that before it names a rebaseline.
pub fn not_compared_note(machine: &str) -> String {
    format!(
        "No baseline for `{machine}`: recorded, not compared. Run perf on a machine class that crates/rdy-qa/qa-baseline.json holds, or pass --skip-perf. Add a machine class only when the project decides to: two runs within 10%, then cargo qa --rebaseline, then commit the file."
    )
}

/// What the gate does with a perf run, decided from two facts: the machine class has no baseline
/// entry, and `--rebaseline` was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TierDecision {
    /// A missing class without `--rebaseline`: nothing is compared, nothing is written, the gate fails.
    NotCompared,
    /// `--rebaseline`: the measures are written as the class's baseline.
    Rebaseline,
    /// A known class: the measures are compared against its baseline.
    Compare,
}

impl TierDecision {
    /// Whether this decision rewrites `qa-baseline.json`.
    pub fn writes_baseline(self) -> bool {
        self == TierDecision::Rebaseline
    }
}

pub fn tier_decision(missing_class: bool, rebaseline: bool) -> TierDecision {
    if rebaseline {
        TierDecision::Rebaseline
    } else if missing_class {
        TierDecision::NotCompared
    } else {
        TierDecision::Compare
    }
}

fn over_ceiling(m: &Measure) -> bool {
    spec_ceiling_ms(&m.op).is_some_and(|c| m.p95_ms > c)
}

fn verdict(m: &Measure, base: Option<f64>, status: Status) -> Verdict {
    Verdict {
        op: m.op.clone(),
        median_ms: m.median_ms,
        p95_ms: m.p95_ms,
        baseline_ms: base,
        delta_pct: base
            .filter(|b| *b > 0.0)
            .map(|b| (m.median_ms - b) / b * 100.0),
        runs: m.runs,
        status,
        pass: status.passes(),
        spec_target: spec_target(&m.op),
    }
}

/// Suffix of the large tier's ops (about 50k blocks, `RDY_QA_DEEP=1` only).
pub const LARGE_SUFFIX: &str = "_50k";

/// The baseline without its large-tier ops: what a typical run is compared against, so the
/// absence of the `_50k` ops is not reported as drift.
pub fn typical_only(base: &Baseline) -> Baseline {
    Baseline {
        machine: base.machine.clone(),
        ops: base
            .ops
            .iter()
            .filter(|(op, _)| !op.ends_with(LARGE_SUFFIX))
            .map(|(op, m)| (op.clone(), m.clone()))
            .collect(),
    }
}

/// The class baseline after a record or rebaseline: the measured ops replace their entries and
/// every other op is kept, so a typical-tier rebaseline never deletes the `_50k` baseline.
pub fn merge_baseline(
    existing: Option<&Baseline>,
    machine: &str,
    measured: &[Measure],
) -> Baseline {
    let mut ops = existing.map(|b| b.ops.clone()).unwrap_or_default();
    for m in measured {
        ops.insert(m.op.clone(), m.clone());
    }
    Baseline {
        machine: machine.to_string(),
        ops,
    }
}

fn cmd(program: &str, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// `"<os> / <cpu> / <storage>"`; never a hostname. Anything unreadable is `unknown`.
pub fn machine_class() -> String {
    let (os, cpu, storage) = if cfg!(target_os = "macos") {
        (
            cmd("sw_vers", &["-productVersion"]).map(|v| format!("macOS {v}")),
            cmd("sysctl", &["-n", "machdep.cpu.brand_string"]),
            cmd("diskutil", &["info", "/"]).and_then(|s| {
                s.lines()
                    .find(|l| l.contains("File System Personality"))
                    .and_then(|l| l.split(':').nth(1))
                    .map(|v| v.trim().to_string())
            }),
        )
    } else if cfg!(windows) {
        (
            // `Microsoft Windows [Version 10.0.26100.1]` from the command interpreter
            cmd("cmd", &["/C", "ver"]).map(|v| {
                v.trim_matches(['[', ']', '\r', '\n', ' '])
                    .replace("[Version ", "")
            }),
            std::env::var("PROCESSOR_IDENTIFIER").ok(),
            // the file system of the drive that holds the working directory
            cmd(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "[IO.DriveInfo]::new([IO.Path]::GetPathRoot((Get-Location).Path)).DriveFormat",
                ],
            ),
        )
    } else {
        (
            std::fs::read_to_string("/etc/os-release")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("PRETTY_NAME="))
                        .map(|l| l[12..].trim_matches('"').to_string())
                }),
            std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split(':').nth(1))
                    .map(|v| v.trim().to_string())
            }),
            cmd("findmnt", &["-n", "-o", "FSTYPE", "-T", "."]),
        )
    };
    let u = |x: Option<String>| {
        x.map(|s| s.replace(" / ", " "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into())
    };
    format!("{} / {} / {}", u(os), u(cpu), u(storage))
}

fn measure(op: &str, runs: usize, mut f: impl FnMut(usize)) -> Measure {
    measure_timed(op, runs, |i| {
        let s = Instant::now();
        f(i);
        s.elapsed()
    })
}

/// Like [`measure`], but `f` times its own run (so setup can stay outside the timed region).
fn measure_timed(op: &str, runs: usize, mut f: impl FnMut(usize) -> Duration) -> Measure {
    let mut t: Vec<f64> = (0..runs).map(|i| f(i).as_secs_f64() * 1000.0).collect();
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Measure {
        op: op.into(),
        median_ms: t[t.len() / 2],
        p95_ms: t[((t.len() * 95) / 100).min(t.len() - 1)],
        runs,
    }
}

/// Runs `f` with the engine's canon and view caches dropped first, outside the timed region:
/// the materialization and graph rebuild that `f` triggers is what gets timed. This is the
/// agent's real pattern (every write invalidates, so the next read rebuilds); warm reads are
/// cache hits that no regression could move past the floor.
fn cold<T>(r: &mut Rdy, f: impl FnOnce(&Rdy) -> T) -> (T, Duration) {
    r.invalidate();
    let s = Instant::now();
    let out = f(r);
    (out, s.elapsed())
}

/// Landings in the `version_position` fixture. With no version tag, `version_position` walks
/// every one of them, so this is what makes the op long enough to measure.
pub const DEEP_LANDINGS: usize = 2000;

/// A project whose canon is [`DEEP_LANDINGS`] landings deep and carries no version tag.
fn deep_history(parent: &std::path::Path) -> Rdy {
    let proj = parent.join("deep");
    std::fs::create_dir_all(&proj).expect("mkdir");
    let mut r = Rdy::init(&proj, "rdy-standard").expect("init");
    for i in 0..DEEP_LANDINGS {
        let view = format!("d{i}");
        write(
            &mut r,
            &view,
            json!([{"op": "create", "type": "doc", "fields": {"name": format!("deep-{i}"), "title": format!("Deep {i}"), "doc_type": "constraints"}}]),
        )
        .expect("deep write");
        land(&mut r, &view).expect("deep land");
    }
    r
}

/// Versions a claim of [`deep_block`] has been updated to (it holds one more: its create).
pub const DEEP_VERSIONS: usize = 100;

/// A project with one claim written [`DEEP_VERSIONS`] + 1 times, each version in its own view and
/// landed. Returns the project and the claim.
fn deep_block(parent: &std::path::Path) -> (Rdy, BlockId) {
    let proj = parent.join("deep-block");
    std::fs::create_dir_all(&proj).expect("mkdir");
    let mut r = Rdy::init(&proj, "rdy-standard").expect("init");
    let res = write(
        &mut r,
        "b0",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "glossary", "title": "Glossary", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "Version 0."}
        ]),
    )
    .expect("deep block write");
    let claim = BlockId::parse(&res.created["$c"]).expect("claim id");
    land(&mut r, "b0").expect("deep block land");
    for i in 1..=DEEP_VERSIONS {
        let view = format!("b{i}");
        write(
            &mut r,
            &view,
            json!([{"op": "update", "id": claim.to_string(), "body": format!("Version {i}.")}]),
        )
        .expect("deep block update");
        land(&mut r, &view).expect("deep block land");
    }
    (r, claim)
}

/// `root` and every block under it.
fn subtree(m: &Materialized, root: &BlockId) -> Vec<BlockId> {
    let mut out = vec![];
    let mut stack = vec![root.clone()];
    while let Some(id) = stack.pop() {
        stack.extend(m.children(Some(&id)).iter().map(|b| b.id.clone()));
        out.push(id);
    }
    out
}

/// What the read ops need from a built project: a doc, its section and a claim under it.
struct Fixture {
    doc_path: String,
    section: BlockId,
    claim: BlockId,
}

/// Looks up the first doc of a `generate_tree` project, its first section and that section's
/// first claim in canon.
fn fixture(r: &Rdy, docs: &[String]) -> Fixture {
    let doc_path = "area-0/doc-0";
    assert_eq!(docs[0], doc_path);
    let doc = r.read().resolve_path(&Scope::Canon, doc_path).expect("doc");
    let m = r.read().materialized(&Scope::Canon).expect("canon");
    let section = m.children(Some(&doc))[0].id.clone();
    let claim = m.children(Some(&section))[0].id.clone();
    Fixture {
        doc_path: doc_path.into(),
        section,
        claim,
    }
}

/// Twenty unlanded changes spread over views `va` and `vb`.
fn pending_writes(r: &mut Rdy, section: &BlockId) {
    for i in 0..20 {
        let view = if i % 2 == 0 { "va" } else { "vb" };
        write(
            r,
            view,
            json!([{"op": "create", "type": "claim", "parent": section.to_string(), "body": format!("Pending {i}.")}]),
        )
        .expect("pending write");
    }
}

/// A `Create` of a claim under `section`: the work a commit's publish does to seed the next state.
fn claim_op(section: &BlockId) -> Op {
    Op::Create {
        block: Block {
            id: BlockId::new("c"),
            block_type: "claim".into(),
            parent: Some(section.clone()),
            order: "V".into(),
            fields: Default::default(),
            body: "Incremental.".into(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        },
    }
}

/// How many runs each op of one tier takes.
struct Runs {
    write: usize,
    read: usize,
    tree: usize,
    materialize_cold: usize,
    incremental: usize,
    /// Runs of `include_200` and `exclude_cold` (each makes a fresh 200-change view).
    view_ops: usize,
    /// Runs of `land_rebase_50` (at most [`LANDING_CLAIMS`]: each lands its own claim edit).
    landing: usize,
    /// Changes in `vr`, in the include source and in every view `tier_views` includes it into.
    view_changes: usize,
    /// Non-empty unpinned views present when `land_rebase_50` lands.
    landing_views: usize,
}

const TYPICAL_RUNS: Runs = Runs {
    write: 30,
    read: 20,
    tree: 20,
    materialize_cold: 10,
    incremental: 20,
    view_ops: 10,
    landing: 5,
    view_changes: 200,
    landing_views: 50,
};

const LARGE_RUNS: Runs = Runs {
    write: 20,
    read: 10,
    tree: 20,
    materialize_cold: 5,
    incremental: 20,
    view_ops: 5,
    landing: 3,
    view_changes: 200,
    landing_views: 50,
};

/// `write_single` and the reads both tiers share, in the order the typical tier has always run
/// them (the reads are timed cold: each run rebuilds what a write would have invalidated).
/// `sfx` is empty for the typical tier and [`LARGE_SUFFIX`] for the large one.
fn tier_reads(out: &mut Vec<Measure>, r: &mut Rdy, fx: &Fixture, sfx: &str, runs: &Runs) {
    let va = Scope::View("va".into());
    let (section, claim, doc_path) = (&fx.section, &fx.claim, fx.doc_path.as_str());
    out.push(measure_timed(&format!("context{sfx}"), runs.read, |_| {
        cold(r, |r| r.read().context(&va, claim).expect("context")).1
    }));
    out.push(measure_timed(&format!("impact{sfx}"), runs.read, |_| {
        cold(r, |r| r.read().impact(&va, claim, 3).expect("impact")).1
    }));
    out.push(measure_timed(
        &format!("resolve_path{sfx}"),
        runs.read,
        |_| {
            cold(r, |r| {
                r.read()
                    .resolve_path(&Scope::Canon, doc_path)
                    .expect("resolve")
            })
            .1
        },
    ));
    out.push(measure(&format!("tree_full{sfx}"), runs.tree, |_| {
        r.read().tree(&Scope::Canon, None, None).expect("tree");
    }));
    // the memoised tree: built once on a warm state (outside the timer), then an Arc clone
    r.read().tree_full(&Scope::Canon).expect("warm the memo");
    out.push(measure(&format!("tree_full_memo{sfx}"), runs.tree, |_| {
        r.read().tree_full(&Scope::Canon).expect("tree_full");
    }));
    // FW-PR1: a full scan of block text (a literal every generated claim holds), first page only
    let needle = rdy_engine::SearchQuery {
        text: "Claim".into(),
        ..Default::default()
    };
    out.push(measure(&format!("search_literal{sfx}"), runs.read, |_| {
        r.read()
            .search(&Scope::Canon, &needle, None, Some(4000))
            .expect("search");
    }));
    // a view's first materialization after a write invalidated the state
    out.push(measure_timed(
        &format!("view_materialize_cold{sfx}"),
        runs.materialize_cold,
        |_| cold(r, |r| r.read().materialized(&va).expect("view")).1,
    ));
    // The incremental step: the view is built (outside the timer), then one Create is applied
    // with `with`, which is exactly the work a commit's publish does to seed the next state.
    let built = r.read().materialized(&va).expect("view");
    let op = [claim_op(section)];
    out.push(measure_timed(
        &format!("view_materialize_incremental{sfx}"),
        runs.incremental,
        |_| {
            let s = Instant::now();
            let next = built.with(&op);
            let took = s.elapsed();
            assert_eq!(next.len(), built.len() + 1);
            took
        },
    ));
    // The last change of every block in the fixture doc, warm (the state is built outside the
    // timer): the cost is one memoised walk per distinct change in the subtree.
    let doc = r
        .read()
        .resolve_path(&Scope::Canon, doc_path)
        .expect("fixture doc");
    let st = r.read();
    let ids = subtree(&st.materialized(&Scope::Canon).expect("canon"), &doc);
    out.push(measure_timed(
        &format!("last_changes_doc{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            let got = st.last_changes(&Scope::Canon, &ids).expect("last changes");
            let took = s.elapsed();
            assert_eq!(got.len(), ids.len());
            took
        },
    ));
}

/// Claims a run of `land_rebase_50` can land an edit of: the touching views edit all of them, so
/// each run's landing intersects exactly the same five views.
const LANDING_CLAIMS: usize = 5;
/// Views that edit the landed claims (the "5 of them touching the landed blocks").
const TOUCHING_VIEWS: usize = 5;
/// Changes (separate writes) in each of the other landing views.
const LANDING_VIEW_CHANGES: usize = 4;

/// `n` one-claim changes in `view`, each its own write, so each is its own change.
fn load_view(r: &mut Rdy, view: &str, section: &BlockId, n: usize) {
    for i in 0..n {
        write(
            r,
            view,
            json!([{"op": "create", "type": "claim", "parent": section.to_string(), "body": format!("Load {view} {i}.")}]),
        )
        .expect("load write");
    }
}

/// A write that creates one new doc, which touches no block any other view writes.
fn doc_write(r: &mut Rdy, view: &str, name: &str) {
    write(
        r,
        view,
        json!([{"op": "create", "type": "doc", "fields": {"name": name, "title": name, "doc_type": "constraints"}}]),
    )
    .expect("doc write");
}

/// The included changes of `view`, as the strings `view_include` takes.
fn change_ids(r: &Rdy, view: &str) -> Vec<String> {
    r.read()
        .included(view)
        .iter()
        .map(|h| h.to_string())
        .collect()
}

/// Open views that are unpinned and non-empty: the ones a landing rebases (M2c reb1).
fn live_unpinned(r: &Rdy) -> usize {
    let st = r.read();
    st.view_names()
        .iter()
        .filter(|n| {
            st.view_head(n).is_some_and(|h| !h.pinned && !h.closed) && !st.included(n).is_empty()
        })
        .count()
}

/// The unpinned view `vr` with its changes. The typical tier makes it before its landings
/// (`propose_land_500_flat`), which rebase it; [`prepare_rebased_view`] does both for the others.
fn make_vr(r: &mut Rdy, fx: &Fixture, runs: &Runs) {
    load_view(r, "vr", &fx.section, runs.view_changes);
}

/// `vr`, then one landing of another view, so `vr` is an unpinned view a landing has rebased.
fn prepare_rebased_view(r: &mut Rdy, fx: &Fixture, runs: &Runs) {
    make_vr(r, fx, runs);
    doc_write(r, "lr", "rebase-vr");
    land(r, "lr").expect("land lr");
}

/// FW-EN1, FW-EN3, FW-EN4: the entity ops on view `ve`: the fixture's canon plus 50 entities and
/// 200 claims that name them and share ten code literals. Run after `tier_views`: the view it
/// leaves behind would change the numbers of the ops before it. Run before `tier_inflight`,
/// which closes every open view (`ve` too) and adds 1k in-flight changes. cc11 adds the carry
/// of the structural layer across one write with the coverage report over it, and the cold
/// coverage report.
fn tier_entities(out: &mut Vec<Measure>, r: &mut Rdy, fx: &Fixture, sfx: &str, runs: &Runs) {
    let ve = Scope::View("ve".into());
    let section = fx.section.to_string();
    let ents: Vec<serde_json::Value> = (0..50)
        .map(|i| json!({"op": "create", "type": "entity", "parent": section, "fields": {"name": format!("Entity {i}"), "aliases": [format!("ent{i}")], "kind": "service"}}))
        .collect();
    write(r, "ve", serde_json::Value::Array(ents)).expect("entities");
    let claims: Vec<serde_json::Value> = (0..200)
        .map(|i| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Entity {} talks to ent{} through `cfg_{}`.", i % 50, (i + 1) % 50, i % 10)}))
        .collect();
    write(r, "ve", serde_json::Value::Array(claims)).expect("claims");
    out.push(measure_timed(
        &format!("lexicon_build{sfx}"),
        runs.read,
        |_| {
            cold(r, |r| {
                r.read().lexicon(&ve).expect("lexicon");
            })
            .1
        },
    ));
    let q = rdy_engine::SearchQuery {
        text: "Entity 7".into(),
        ..Default::default()
    };
    out.push(measure(&format!("entity_search{sfx}"), runs.read, |_| {
        r.read().search(&ve, &q, None, Some(4000)).expect("search");
    }));
    // cc14 (FW-SR1, FW-CV2): search_literal's query, every hit scored and sorted lowest first
    let by_coverage = rdy_engine::SearchQuery {
        text: "Claim".into(),
        filters: rdy_engine::search::SearchFilters {
            sort: Some("coverage".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    out.push(measure(
        &format!("search_coverage_sort{sfx}"),
        runs.read,
        |_| {
            r.read()
                .search(&ve, &by_coverage, None, Some(4000))
                .expect("search");
        },
    ));
    out.push(measure_timed(
        &format!("suggestions_after_write{sfx}"),
        runs.write,
        |i| {
            let w = write(r, "ve", json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Entity {} and ent{} use `cfg_1` ({i}).", i % 50, (i + 7) % 50)}]))
                .expect("write");
            let change: Hash = w.change.parse().expect("change");
            let s = Instant::now();
            r.read().suggestions(&ve, &change).expect("suggestions");
            s.elapsed()
        },
    ));
    out.push(measure_timed(
        &format!("coverage_all{sfx}"),
        runs.read,
        |_| {
            cold(r, |r| {
                r.read().coverage_issues(&ve).expect("coverage issues");
            })
            .1
        },
    ));
    // cc11 (FW-PF2 D-V3JSY: the carry stays inside the read budget): what a write reply reads
    // for its coverage (`coverage_change`, cc16). Outside the timer: the view's coverage on the
    // state before, as the previous reply read it (its score; no touched pages), one
    // single-claim write to the fixture's first doc (its subtree holds this tier's 250 entities
    // and claims and more, so the doc's `linked_from_outside` walk is in the timed path), and
    // the write's ops read back. Timed: the carry `Built::after` made for that write
    // (`carry_for_perf`, the same call), then `coverage_change` from the state before to the
    // state after for the written blocks: the score before (memoised), the score after (the
    // coverage issues carried from the state before, fix round 2) and the touched page's
    // rollup before and after. It counts no entity kinds (fix round 3).
    out.push(measure_timed(
        &format!("coverage_carry{sfx}"),
        runs.write,
        |i| {
            let prev = r.read();
            rdy_engine::coverage::coverage_change(&prev, &ve, &prev, &ve, &BTreeSet::new())
                .expect("coverage");
            let w = write(r, "ve", json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Entity {} is checked ({i}).", i % 50)}]))
                .expect("write");
            let next = r.read();
            let change: Hash = w.change.parse().expect("change");
            let ops = next.reader().change(&change).expect("change").ops;
            let touched: BTreeSet<BlockId> = ops.iter().map(|o| o.block_id().clone()).collect();
            let builds = rdy_engine::coverage::state_layer_builds();
            let kinds = rdy_engine::coverage::kinds_builds();
            let s = Instant::now();
            let carried =
                rdy_engine::coverage::carry_for_perf(&prev, &next, &ve, &ops).expect("carry");
            let got = rdy_engine::coverage::coverage_change(&prev, &ve, &next, &ve, &touched)
                .expect("coverage change");
            let t = s.elapsed();
            std::hint::black_box(&got);
            assert!(carried.is_some(), "a single-claim write carries the layer");
            assert_eq!(got.pages.len(), 1, "the written doc's page");
            assert_eq!(
                rdy_engine::coverage::state_layer_builds(),
                builds,
                "the score after reads carried coverage issues"
            );
            assert_eq!(
                rdy_engine::coverage::kinds_builds(),
                kinds,
                "a write reply counts no entity kinds"
            );
            t
        },
    ));
    out.push(measure_timed(
        &format!("coverage_report_cold{sfx}"),
        runs.read,
        |_| {
            cold(r, |r| {
                r.read()
                    .coverage_report(&ve, None)
                    .expect("coverage report");
            })
            .1
        },
    ));
    out.push(coverage_hub(
        &format!("coverage_carry_hub{sfx}"),
        runs,
        COVERAGE_HUB_DESCRIBERS,
    ));
}

/// Claims that describe the hub term in `coverage_carry_hub`.
pub const COVERAGE_HUB_DESCRIBERS: usize = 2000;

/// What a write reply reads for its coverage after a body edit of a hub entity (final review
/// I1), on a project of its own: a term (in a draft section, so its edit needs no briefing)
/// that `describers` claims in a stable section describe, each governed through it by a live
/// decision that affects it, lands. Each run edits the
/// term's body in view `hv` (untimed, with the view's score before it, as the previous reply
/// read it); the timed part is the call `coverage_carry` times: the carry `Built::after` made
/// (`carry_for_perf`), then `coverage_change` for the written block. A body edit changes no
/// entry of the blocks that point at the term, so the carry recomputes O(1) entries, not one
/// per describer (`cc11_a_body_edit_of_a_hub_recomputes_o1_entries` pins the count).
fn coverage_hub(op: &str, runs: &Runs, describers: usize) -> Measure {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut r = Rdy::init(dir.path(), "rdy-standard").expect("init");
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$o", "fields": {"name": "hub", "title": "Hub", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$terms", "parent": "$o", "fields": {"title": "Terms"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$o", "fields": {"title": "Rules", "lifecycle": "stable"}}),
        json!({"op": "create", "type": "term", "id": "$t", "parent": "$terms", "fields": {"name": "Hub"}, "body": "The centre."}),
        json!({"op": "create", "type": "decision", "parent": "$s",
            "fields": {"statement": "The hub is audited", "status": "proposed"},
            "links": {"affects": [{"target": "$t"}]}}),
    ];
    ops.extend((0..describers).map(|k| {
        json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("Rule {k} holds."),
            "links": {"describes": [{"target": "$t"}]}})
    }));
    // the claims are stable normative content: the seed is justified, or it would not land
    // (D-ME2HD)
    let w = r
        .write(
            &writer(),
            rdy_engine::WriteRequest {
                view: "seed".into(),
                ops: crate::fixtures::parse_test_ops(serde_json::Value::Array(ops))
                    .expect("the hub's ops"),
                justification: Some(rdy_model::Justification::Editorial {
                    class: rdy_model::EditorialClass::Clarify,
                    reason: "seed the hub".into(),
                }),
                message: String::new(),
            },
        )
        .expect("the hub");
    land(&mut r, "seed").expect("land the hub");
    let term = w.created.get("$t").expect("the term").to_string();
    let hv = Scope::View("hv".into());
    write(
        &mut r,
        "hv",
        json!([{"op": "update", "id": term, "fields": {"name": "Hub"}, "body": "The centre, 0."}]),
    )
    .expect("seed the view");
    measure_timed(op, runs.write, |i| {
        let prev = r.read();
        rdy_engine::coverage::coverage_change(&prev, &hv, &prev, &hv, &BTreeSet::new())
            .expect("coverage");
        let w = write(
            &mut r,
            "hv",
            json!([{"op": "update", "id": term, "fields": {"name": "Hub"}, "body": format!("The centre, {}.", i + 1)}]),
        )
        .expect("a body edit of the hub");
        let next = r.read();
        let change: Hash = w.change.parse().expect("change");
        let ops = next.reader().change(&change).expect("change").ops;
        let touched: BTreeSet<BlockId> = ops.iter().map(|o| o.block_id().clone()).collect();
        let entries = rdy_engine::coverage::carried_entries();
        let s = Instant::now();
        let carried = rdy_engine::coverage::carry_for_perf(&prev, &next, &hv, &ops).expect("carry");
        let got = rdy_engine::coverage::coverage_change(&prev, &hv, &next, &hv, &touched)
            .expect("coverage change");
        let t = s.elapsed();
        std::hint::black_box(&got);
        assert!(carried.is_some(), "a body edit carries the layer");
        assert!(
            rdy_engine::coverage::carried_entries() - entries <= 8,
            "a body edit recomputes O(1) entries"
        );
        t
    })
}

/// The view ops on a project whose `vr` is an unpinned view a landing has rebased: the cold
/// materialization of it, include, exclude, a fresh view's cold and incremental reads, one landing
/// with `runs.landing_views` live views, and the view list. Run last in a tier, because the
/// views it leaves behind would change the numbers of the ops before it.
fn tier_views(out: &mut Vec<Measure>, r: &mut Rdy, fx: &Fixture, sfx: &str, runs: &Runs) {
    assert!(runs.landing <= LANDING_CLAIMS, "one claim per landing run");
    let human = writer();
    // `vr` was rebased by the tier's landings: it reads on canon's head, through Rebase ops
    let source = change_ids(r, "vr");
    assert_eq!(source.len(), runs.view_changes, "vr holds its changes");
    assert_eq!(
        r.read().effective_base("vr"),
        r.read().canon_head(),
        "vr was not rebased onto canon's head"
    );
    {
        let st = r.read();
        let ops = st.reader().view_op_ids("vr").expect("vr's ops");
        let rebases = ops
            .iter()
            .filter(|h| {
                matches!(
                    st.reader().view_op(h).expect("op").op,
                    rdy_store::view::ViewOpKind::Rebase { .. }
                )
            })
            .count();
        assert!(rebases > 0, "vr's chain has no Rebase op");
    }
    let vr = Scope::View("vr".into());
    out.push(measure_timed(
        &format!("view_materialize_after_rebase{sfx}"),
        runs.materialize_cold,
        |_| cold(r, |r| r.read().materialized(&vr).expect("vr")).1,
    ));

    let mut scratch: Vec<String> = vec![];
    // include 200 changes from `vr` into a fresh view, deps resolved
    out.push(measure(&format!("include_200{sfx}"), runs.view_ops, |i| {
        let name = format!("inc{i}");
        let res = r.view_include(&human, &name, &source).expect("include");
        assert_eq!(res.added.len(), runs.view_changes);
        scratch.push(name);
    }));
    // exclude one change from a built 200-change view, then read it: the rebuild
    out.push(measure_timed(
        &format!("exclude_cold{sfx}"),
        runs.view_ops,
        |i| {
            let name = format!("ex{i}");
            r.view_include(&human, &name, &source).expect("include");
            scratch.push(name.clone());
            let scope = Scope::View(name.clone());
            r.read().materialized(&scope).expect("build the view");
            let last = source[source.len() - 1].clone();
            let s = Instant::now();
            r.view_exclude(&human, &name, &[last], false)
                .expect("exclude");
            let built = r.read().materialized(&scope).expect("rebuild");
            let took = s.elapsed();
            assert!(!built.is_empty());
            took
        },
    ));
    // a fresh 200-change view (never rebased), cold; then one write into it and the read
    r.view_include(&human, "vc", &source).expect("include vc");
    scratch.push("vc".into());
    let vc = Scope::View("vc".into());
    out.push(measure_timed(
        &format!("view_cold{sfx}"),
        runs.materialize_cold,
        |_| cold(r, |r| r.read().materialized(&vc).expect("vc")).1,
    ));
    let section = fx.section.to_string();
    out.push(measure_timed(
        &format!("view_incremental{sfx}"),
        runs.incremental,
        |i| {
            write(
                r,
                "vc",
                json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Inc {i}.")}]),
            )
            .expect("write into vc");
            let s = Instant::now();
            let built = r.read().materialized(&vc).expect("vc");
            let took = s.elapsed();
            assert!(!built.is_empty());
            took
        },
    ));
    // the scratch views are done: closed views are not rebased, so the landing below sees only
    // the views it is meant to
    r.view_close(&human, &scratch, "perf scratch")
        .expect("close the scratch views");

    // `landing_views` live views: the ones already there, then `lv<k>`. The first
    // TOUCHING_VIEWS edit the claims the runs land; the rest create docs.
    let claims: Vec<BlockId> = {
        let canon = r.read().materialized(&Scope::Canon).expect("canon");
        canon
            .children(Some(&fx.section))
            .iter()
            .take(LANDING_CLAIMS)
            .map(|b| b.id.clone())
            .collect()
    };
    assert_eq!(claims.len(), LANDING_CLAIMS, "claims to edit");
    let others = runs.landing_views - live_unpinned(r);
    for k in 0..others {
        let name = format!("lv{k}");
        let docs = if k < TOUCHING_VIEWS {
            let edits: Vec<_> = claims
                .iter()
                .map(|c| json!({"op": "update", "id": c.to_string(), "body": format!("Mine {k} {c}.")}))
                .collect();
            write(r, &name, json!(edits)).expect("touching write");
            LANDING_VIEW_CHANGES - 1
        } else {
            LANDING_VIEW_CHANGES
        };
        for d in 0..docs {
            doc_write(r, &name, &format!("lv-{k}-{d}"));
        }
    }
    assert_eq!(live_unpinned(r), runs.landing_views, "the views to rebase");
    out.push(measure_timed(
        &format!("land_rebase_50{sfx}"),
        runs.landing,
        |i| {
            let name = format!("ln{i}");
            write(
                r,
                &name,
                json!([{"op": "update", "id": claims[i].to_string(), "body": format!("Landed {i}.")}]),
            )
            .expect("landing view write");
            let s = Instant::now();
            land(r, &name).expect("land");
            s.elapsed()
        },
    ));
    assert!(
        !r.read()
            .conflicts(&Scope::View("lv0".into()))
            .expect("lv0")
            .is_empty(),
        "the touching views carry the landing's conflicts"
    );

    // the list over every view there is, closed ones included
    let now = now_ms();
    out.push(measure_timed(
        &format!("view_ls_50{sfx}"),
        runs.read,
        |_| cold(r, |r| r.read().view_list(true, 14, now).expect("list")).1,
    ));
    let listed = r.read().view_list(true, 14, now).expect("list").len();
    assert!(listed >= runs.landing_views, "{listed} views listed");

    // M2c3: a briefing over the landing claims with the views above live (the touching ones change
    // those claims), the consequences of a fresh include, and a proposal's consequences for canon
    let cov = Coverage {
        ids: claims.iter().map(|c| c.to_string()).collect(),
        path: None,
    };
    out.push(measure_timed(
        &format!("brief_inflight_50{sfx}"),
        runs.read,
        |_| {
            let st = r.read();
            let s = Instant::now();
            let b = st.brief(&Scope::Canon, &cov, None).expect("brief");
            let took = s.elapsed();
            assert!(
                !b.inflight.views.is_empty(),
                "the touching views are in flight"
            );
            took
        },
    ));
    out.push(measure_timed(
        &format!("view_consequences_200{sfx}"),
        runs.view_ops,
        |i| {
            let name = format!("vq{i}");
            let before = r.read();
            let res = r.view_include(&human, &name, &source).expect("include");
            let after = r.read();
            let head: Hash = res.head.parse().expect("head");
            let changes: Vec<Hash> = res
                .added
                .iter()
                .chain(&res.added_deps)
                .map(|h| h.parse().expect("change"))
                .collect();
            let s = Instant::now();
            let delta = rdy_engine::tensions::tension_delta(&before, &after, Some(&changes))
                .expect("tension delta");
            after
                .view_consequences(&before, &name, &head, Some(&changes), &delta, None)
                .expect("view consequences");
            s.elapsed()
        },
    ));
    r.read()
        .graph(&Scope::Canon)
        .expect("canon's graph, built once");
    out.push(measure_timed(
        &format!("landing_consequences{sfx}"),
        runs.view_ops,
        |i| {
            let name = format!("pq{i}");
            write(
                r,
                &name,
                json!([{"op": "update", "id": claims[i % claims.len()].to_string(), "body": format!("Proposed {i}.")}]),
            )
            .expect("proposal write");
            let p = r.propose(&human, &name, &name, None).expect("propose");
            let version: Hash = p.id.parse().expect("version");
            let st = r.read();
            let s = Instant::now();
            st.landing_consequences(&version, None).expect("consequences");
            s.elapsed()
        },
    ));
}

/// The decision-intake ops (plan Decision intake, D-JV6Z8): the needs-you queue with every open
/// proposal carded, and one relayed snooze. Two proposals with a summary are made first (untimed),
/// so the queue holds cards beside whatever the tier's earlier ops left open. Run after the view
/// ops, since the proposals it leaves behind would move the ops before it. The snooze is an
/// `ANSWER` record bound to no session of the query, so every run answers the same first item.
fn tier_intake(out: &mut Vec<Measure>, r: &mut Rdy, sfx: &str, runs: usize) {
    let human = writer();
    for i in 0..2 {
        let name = format!("intake{i}");
        write(
            r,
            &name,
            json!([{"op": "create", "type": "doc", "fields": {"name": name, "title": "Intake", "doc_type": "overview"}}]),
        )
        .expect("intake write");
        r.propose_with(
            &human,
            &name,
            &name,
            None,
            Some("Perf intake proposal."),
            None,
        )
        .expect("intake propose");
    }
    let query = PendingQuery {
        person: crate::intake::PERSON.into(),
        session_ref: None,
        max_tokens: CARD_DEFAULT_TOKENS,
    };
    out.push(measure(&format!("pending{sfx}"), runs, |_| {
        let p = r.read().pending(&query).expect("pending");
        assert!(!p.items.is_empty(), "the queue holds no card");
    }));
    let first = r.read().pending(&query).expect("pending").items.remove(0);
    let relay = RelayInput {
        evidence: Some("later".into()),
        question: Some("Shall I record your answer?".into()),
        session_ref: Some("perf-chat".into()),
        ..Default::default()
    };
    let agent = Session::agent("agent:relay".into(), Some("perf".into()), Role::Writer)
        .expect("agent session");
    out.push(measure(&format!("answer_later{sfx}"), runs, |_| {
        let req = AnswerRequest {
            r#ref: first.r#ref.clone(),
            option: "later".into(),
            card_hash: Some(first.card_hash.clone()),
            relay: relay.clone(),
            ..Default::default()
        };
        r.answer(&agent, crate::intake::PERSON, req)
            .expect("answer later");
    }));
}

/// Changes in flight for the `_1k` ops.
const INFLIGHT_N: usize = 1000;

/// Views the in-flight fixture spreads its changes over: `inf0` … `inf19`.
const INFLIGHT_VIEWS: usize = 20;

/// `n` single-op changes, round-robin across the views `inf0` … `inf19`, each an update of a
/// distinct claim of canon (the first `n` claim ids by id, skipping the fixture's claim); `inf0`
/// also updates the fixture's claim, so its impact crosses in-flight edits. Asserts the in-flight
/// set holds at least `n` changes.
fn inflight_views(r: &mut Rdy, fx: &Fixture, n: usize) {
    let mut ids: Vec<BlockId> = {
        let canon = r.read().materialized(&Scope::Canon).expect("canon");
        canon
            .iter()
            .filter(|b| b.block_type == "claim" && b.id != fx.claim)
            .map(|b| b.id.clone())
            .collect()
    };
    ids.sort();
    ids.truncate(n);
    assert_eq!(
        ids.len(),
        n,
        "canon has {n} claims to edit besides the fixture's"
    );
    write(
        r,
        "inf0",
        json!([{"op": "update", "id": fx.claim.to_string(), "body": "in flight claim"}]),
    )
    .expect("update the fixture claim in inf0");
    for (i, id) in ids.iter().enumerate() {
        write(
            r,
            &format!("inf{}", i % INFLIGHT_VIEWS),
            json!([{"op": "update", "id": id.to_string(), "body": format!("in flight {i}")}]),
        )
        .expect("in-flight write");
    }
    let held = r.read().inflight_set().expect("inflight set").changes.len();
    assert!(held >= n, "{held} changes in flight, wanted {n}");
}

/// The in-flight ops (M2d1): the cold build of the in-flight state, the carry of one clean commit,
/// the warm reads of `context` and `impact` in the `inflight` scope and in a view that holds
/// in-flight edits, and the coordination graph's cold build, with `n` changes in flight (the op
/// names say `1k`, as `tier_views` keeps `_200` on a small tree). The reads time a warm state: the
/// graph is built once per published state, and the cold build has its own op. Run after
/// `tier_views`, on the same project.
fn tier_inflight(
    out: &mut Vec<Measure>,
    r: &mut Rdy,
    fx: &Fixture,
    sfx: &str,
    runs: &Runs,
    n: usize,
) {
    // the views the earlier tiers left open hold conflicts (the landing views edit claims a landing
    // changed), and a conflicted in-flight build is never carried: close them, so the in-flight
    // state is the `inf*` views' and the carry is the one a clean state gets
    let open: Vec<String> = {
        let st = r.read();
        st.view_names()
            .into_iter()
            .filter(|v| st.view_head(v).is_some_and(|h| !h.closed))
            .collect()
    };
    r.view_close(
        &writer(),
        &open,
        "perf: the in-flight ops measure their own views",
    )
    .expect("close the views left open");
    inflight_views(r, fx, n);
    let inflight = Scope::Inflight;
    out.push(measure_timed(
        &format!("inflight_build_1k{sfx}"),
        runs.materialize_cold,
        |_| cold(r, |r| r.read().graph(&inflight).expect("inflight graph")).1,
    ));
    // the carry: the state is built (outside the timer), one clean commit into an in-flight view
    // seeds the next state, and the timed part is the read of it
    let section = fx.section.to_string();
    out.push(measure_timed(
        &format!("inflight_carry{sfx}"),
        runs.incremental,
        |i| {
            r.read().materialized(&inflight).expect("warm inflight");
            write(
                r,
                "inf1",
                json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Carried {i}.")}]),
            )
            .expect("carried write");
            assert!(
                r.read().is_built(&inflight).0,
                "the commit did not carry the in-flight build"
            );
            let s = Instant::now();
            let built = r.read().materialized(&inflight).expect("inflight");
            let took = s.elapsed();
            assert!(!built.is_empty());
            took
        },
    ));
    // warm reads: the state and its graph are built once, before the runs
    let st = r.read();
    st.graph(&inflight).expect("inflight graph");
    out.push(measure_timed(
        &format!("context_inflight_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            let c = st.context(&inflight, &fx.claim).expect("context");
            let took = s.elapsed();
            assert!(
                !c.inflight.is_empty(),
                "the fixture claim is edited in flight"
            );
            took
        },
    ));
    out.push(measure_timed(
        &format!("impact_inflight_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            st.impact(&inflight, &fx.claim, 3).expect("impact");
            s.elapsed()
        },
    ));
    let inf0 = Scope::View("inf0".into());
    st.graph(&inf0).expect("inf0's graph");
    out.push(measure_timed(
        &format!("context_view_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            st.context(&inf0, &fx.claim).expect("context");
            s.elapsed()
        },
    ));
    out.push(measure_timed(
        &format!("impact_view_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            st.impact(&inf0, &fx.claim, 3).expect("impact");
            s.elapsed()
        },
    ));
    drop(st);
    out.push(measure_timed(
        &format!("coord_build_1k{sfx}"),
        runs.materialize_cold,
        |_| cold(r, |r| r.read().coord().expect("coord")).1,
    ));
}

/// Citing claims the tension ops add on top of the in-flight fixture.
const TENSION_CITING: usize = 50;

/// The tension ops (M2d2): the carry of the tension set across one commit, `on_change` for one
/// write, the writer's post-reply settle, the cold builds of the set and of its canon part, and
/// the land message's tension check, with `n` changes in flight (`1k` in the names, as in
/// [`tier_inflight`]). Run right after `tier_inflight`, on the same project: it reuses the `n`
/// changes left in `inf0` … `inf19` and adds `citing` claims written round-robin into those views,
/// each citing a claim another view updated, so premise shifts exist (asserts at least `citing`
/// tensions, untimed).
fn tier_tensions(
    out: &mut Vec<Measure>,
    r: &mut Rdy,
    fx: &Fixture,
    sfx: &str,
    runs: &Runs,
    n: usize,
    citing: usize,
) {
    // the claims `inflight_views` updated are the first `n` by id (besides the fixture's): each
    // `ids[i]` is in `inf{i % 20}`. A fresh claim is one past them.
    let ids: Vec<BlockId> = {
        let canon = r.read().materialized(&Scope::Canon).expect("canon");
        let mut v: Vec<BlockId> = canon
            .iter()
            .filter(|b| b.block_type == "claim" && b.id != fx.claim)
            .map(|b| b.id.clone())
            .collect();
        v.sort();
        v
    };
    let (edited, fresh) = ids.split_at(n);
    assert!(
        edited.len() > citing && fresh.len() >= 3 * runs.incremental,
        "canon has claims to cite and to edit besides the in-flight fixture's"
    );
    let section = fx.section.to_string();
    for k in 0..citing {
        // the claim `k + 1` is updated in the next view round-robin: never the citer's own
        write(
            r,
            &format!("inf{}", k % INFLIGHT_VIEWS),
            json!([{"op": "create", "type": "claim", "parent": section,
                "body": format!("Builds on {{{{{}}}}}.", edited[k + 1])}]),
        )
        .expect("a citing claim");
    }
    let held = r.read().tensions().expect("tensions").len();
    assert!(held >= citing, "{held} tensions, wanted {citing}");
    let mut fresh = fresh.iter();
    // the carry: the state's set is built (outside the timer); the timed part is one update of a
    // fresh canon claim into `inf0`, whose write carries the set, logs its moves and seals its
    // batch (plan M2e2, founder decision C); the read after it finds the set built
    out.push(measure_timed(
        &format!("tension_carry_1k{sfx}"),
        runs.incremental,
        |i| {
            r.read().tensions().expect("warm tensions");
            let id = fresh.next().expect("a fresh claim");
            let s = Instant::now();
            write(
                r,
                "inf0",
                json!([{"op": "update", "id": id.to_string(), "body": format!("Carried {i}.")}]),
            )
            .expect("carried write");
            let took = s.elapsed();
            let st = r.read();
            st.tensions().expect("tensions");
            assert_eq!(
                st.tensions_carried(),
                Some(true),
                "the commit did not carry the tension set"
            );
            took
        },
    ));
    // a close that resolves 50 tensions: outside the timer, agent `tlog{i}` writes 50 one-op
    // updates into its view `tlog{i}` of claims an in-flight view also updates (each opens one
    // edit collision); the timed part is the close, which logs one record of every move
    out.push(measure_timed(
        &format!("tension_log_close_50_1k{sfx}"),
        runs.incremental,
        |i| {
            let name = format!("tlog{i}");
            let agent = crate::tensions::ag(&name);
            // 50 at 1k in-flight changes; a small tree has fewer claims in flight
            let colliding = edited.len().min(50);
            for (k, id) in edited.iter().take(colliding).enumerate() {
                crate::fixtures::write_as(
                    r,
                    &agent,
                    &name,
                    json!([{"op": "update", "id": id.to_string(), "body": format!("Logged {i} {k}.")}]),
                )
                .expect("a colliding write");
            }
            r.read().tensions().expect("warm tensions");
            let s = Instant::now();
            r.view_close(&agent, std::slice::from_ref(&name), "perf close")
                .expect("close");
            let took = s.elapsed();
            let (kind, h) = *r.store().last_batch().last().expect("the close's batch");
            assert_eq!(kind, rdy_store::kinds::TRANSITION, "the close logged its moves");
            let rec = r.read().reader().transitions(&h).expect("the record");
            assert!(
                rec.resolved.len() >= colliding,
                "{} resolved",
                rec.resolved.len()
            );
            took
        },
    ));
    // `on_change` of one write, as the write response computes it: the tension delta between the
    // states before and after (their sets are built, the second one by the carry) and the
    // report for the view
    out.push(measure_timed(
        &format!("tension_on_change_1k{sfx}"),
        runs.incremental,
        |i| {
            let before = r.read();
            before.tensions().expect("warm tensions");
            let w = write(
                r,
                "inf1",
                json!([{"op": "create", "type": "claim", "parent": section,
                    "body": format!("Builds on {{{{{}}}}}. Run {i}.", edited[2])}]),
            )
            .expect("a citing write");
            let change: Hash = w.change.parse().expect("change");
            let after = r.read();
            let s = Instant::now();
            let delta = rdy_engine::tensions::tension_delta(&before, &after, Some(&[change]))
                .expect("delta");
            let o = rdy_engine::tensions::delta::on_change(&before, &after, "inf1", None, &delta)
                .expect("on_change");
            let took = s.elapsed();
            assert!(!o.tensions.is_empty(), "the write opened a premise shift");
            took
        },
    ));
    // `on_change` of a delete: a delete never carries (it takes a block out of reads the seeds
    // do not cover), so the response builds the in-flight part of the state after and diffs
    // it; the canon part both sets share is not copied or diffed
    out.push(measure_timed(
        &format!("tension_on_change_delete_1k{sfx}"),
        runs.incremental,
        |_| {
            let before = r.read();
            before.tensions().expect("warm tensions");
            let id = fresh.next().expect("a fresh claim");
            let w = write(r, "inf1", json!([{"op": "delete", "id": id.to_string()}]))
                .expect("a delete");
            let change: Hash = w.change.parse().expect("change");
            let after = r.read();
            let s = Instant::now();
            let delta = rdy_engine::tensions::tension_delta(&before, &after, Some(&[change]))
                .expect("delta");
            rdy_engine::tensions::delta::on_change(&before, &after, "inf1", None, &delta)
                .expect("on_change");
            let took = s.elapsed();
            assert_eq!(after.tensions_carried(), Some(false), "a delete rebuilds");
            took
        },
    ));
    // `on_change` of a view op: one of inf2's changes included into a fresh view (its views
    // change; the write carries the set across it to log its moves, plan M2e2)
    let human = writer();
    let inf2: Vec<String> = r
        .read()
        .included("inf2")
        .iter()
        .map(ToString::to_string)
        .collect();
    let picked = inf2.last().expect("inf2 holds changes").clone();
    out.push(measure_timed(
        &format!("tension_on_change_view_op_1k{sfx}"),
        runs.incremental,
        |i| {
            let name = format!("tvo{i}");
            let before = r.read();
            before.tensions().expect("warm tensions");
            let res = r
                .view_include(&human, &name, std::slice::from_ref(&picked))
                .expect("include");
            let changes: Vec<Hash> = res
                .added
                .iter()
                .chain(&res.added_deps)
                .map(|h| h.parse().expect("change"))
                .collect();
            let after = r.read();
            let s = Instant::now();
            let delta = rdy_engine::tensions::tension_delta(&before, &after, Some(&changes))
                .expect("delta");
            rdy_engine::tensions::delta::on_change(&before, &after, &name, None, &delta)
                .expect("on_change");
            s.elapsed()
        },
    ));
    out.push(measure_timed(
        &format!("tensions_full_1k{sfx}"),
        runs.materialize_cold,
        |_| cold(r, |r| r.read().tensions_rebuilt().expect("tensions").len()).1,
    ));
    out.push(measure_timed(
        &format!("tensions_canon{sfx}"),
        runs.materialize_cold,
        |_| {
            cold(r, |r| {
                r.read()
                    .canon_tensions_rebuilt()
                    .expect("canon tensions")
                    .len()
            })
            .1
        },
    ));
    // the land message's check, on a built set
    let st = r.read();
    st.tensions().expect("tensions");
    let mine: Vec<Hash> = st.included("inf2").to_vec();
    assert!(!mine.is_empty(), "inf2 holds changes");
    out.push(measure_timed(
        &format!("gate_tensions_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            st.proposal_tensions(
                "inf2",
                &mine,
                &BTreeSet::new(),
                rdy_engine::PROPOSAL_TENSIONS_MAX,
            )
            .expect("proposal tensions");
            s.elapsed()
        },
    ));
    // value disagreement (cc5): a value with a unit is written once into `inf1` (untimed); each
    // run then writes a claim that describes it and states another number in its unit, and the
    // timed part is the tension delta and report of that write, as in `tension_on_change_1k`
    let v = write(
        r,
        "inf1",
        json!([{"op": "create", "type": "value", "id": "$v", "parent": section,
            "fields": {"name": "Perf retry limit", "value": "5", "unit": "s"}}]),
    )
    .expect("a value");
    let value = v.created.get("$v").expect("the value id").to_string();
    out.push(measure_timed(
        &format!("tension_value_1k{sfx}"),
        runs.incremental,
        |i| {
            let before = r.read();
            before.tensions().expect("warm tensions");
            let w = write(
                r,
                "inf1",
                json!([{"op": "create", "type": "claim", "parent": section,
                    "body": format!("A job retries for {} s.", i + 10),
                    "links": {"describes": [{"target": value}]}}]),
            )
            .expect("a describing write");
            let change: Hash = w.change.parse().expect("change");
            let after = r.read();
            let s = Instant::now();
            let delta = rdy_engine::tensions::tension_delta(&before, &after, Some(&[change]))
                .expect("delta");
            rdy_engine::tensions::delta::on_change(&before, &after, "inf1", None, &delta)
                .expect("on_change");
            let took = s.elapsed();
            assert!(
                delta
                    .opened
                    .iter()
                    .any(|t| t.kind == rdy_engine::tensions::TensionKind::ValueDisagreement),
                "the write opened a value disagreement"
            );
            took
        },
    ));
    // restatement drift (cc7): one 20-word prose block per run and 50 blocks that restate it are
    // written once and landed (untimed; the run blocks restate each other too; a drift judges a
    // view's net edit, so the edited text must be one the view started from); each run then
    // edits its block inside the shared text in view `tdrift`, and the timed part is the tension
    // delta and report of that write, as in `tension_on_change_1k`. The 1k in-flight changes stay.
    const SAID: &str = "Every queued job retries for five seconds and then reports one failure to its owner through the shared alert channel.";
    let mut ops: Vec<serde_json::Value> = (0..runs.incremental)
        .map(|k| {
            json!({"op": "create", "type": "prose", "id": format!("$x{k}"), "parent": section,
                "body": SAID})
        })
        .collect();
    ops.extend((0..50).map(|k| {
        json!({"op": "create", "type": "prose", "parent": section,
            "body": format!("Restated {k}: {SAID}")})
    }));
    let d = write(r, "tdset", serde_json::Value::Array(ops)).expect("restated blocks");
    land(r, "tdset").expect("land the restated blocks");
    let edited: Vec<String> = (0..runs.incremental)
        .map(|k| {
            d.created
                .get(&format!("$x{k}"))
                .expect("a restated block")
                .to_string()
        })
        .collect();
    out.push(measure_timed(
        &format!("tension_drift_1k{sfx}"),
        runs.incremental,
        |i| {
            let before = r.read();
            before.tensions().expect("warm tensions");
            let w = write(
                r,
                "tdrift",
                json!([{"op": "update", "id": edited[i], "body": SAID.replace("five", "ten")}]),
            )
            .expect("an edit of restated text");
            let change: Hash = w.change.parse().expect("change");
            let after = r.read();
            let s = Instant::now();
            let delta = rdy_engine::tensions::tension_delta(&before, &after, Some(&[change]))
                .expect("delta");
            rdy_engine::tensions::delta::on_change(&before, &after, "tdrift", None, &delta)
                .expect("on_change");
            let took = s.elapsed();
            assert!(
                delta
                    .opened
                    .iter()
                    .any(|t| t.kind == rdy_engine::tensions::TensionKind::RestatementDrift),
                "the write opened a restatement drift"
            );
            took
        },
    ));
    out.push(drift_canon(
        &format!("tensions_canon_drift{sfx}"),
        runs,
        2 * n,
    ));
    out.push(drift_canon_deep(
        &format!("tensions_canon_drift_deep{sfx}"),
        runs,
        n / 2,
    ));
}

/// The review ops (M2e1): the queue of review requests, the first request with its case file and
/// hash, the read-side lookup of a lease-less submit, a reviewer's verdict with its carry and
/// settle (leased, and lease-less as the daemon's writer runs it), and a person's acceptance of
/// the advice it carried, with `1k` in-flight changes in 20 views (the names say `1k` as in
/// [`tier_inflight`]). Run right after `tier_tensions`, on the same project. The writer is
/// `human:qa`; the reviewer is `agent:perf-reviewer` with the reviewer role. The submit runs come
/// first and each advises blocking; each accept run then accepts the tension one leased submit
/// run opened. Last, the queue over a sparse area, on a project of its own (`area`: its docs and
/// edited claims, see [`review_area`]).
fn tier_reviews(out: &mut Vec<Measure>, r: &mut Rdy, sfx: &str, runs: &Runs, area: (usize, usize)) {
    use rdy_engine::semantic::accept_advice::AcceptInfo;
    use rdy_engine::semantic::candidates::request_label;
    use rdy_engine::semantic::case::case_hash;
    use rdy_engine::semantic::submit::{CheckedSubmit, CitationRequest, ReviewSubmitRequest};
    use rdy_engine::tensions::api::AcceptRequest;
    use rdy_engine::tensions::{TensionKind, TensionSeverity, tension_label};
    let actor = "agent:perf-reviewer";
    let reviewer = Session::agent(actor.into(), Some("perf".into()), Role::Reviewer)
        .expect("a reviewer session");
    let human = writer();
    let semantic_held = |st: &rdy_engine::ReadState| {
        st.tensions()
            .expect("tensions")
            .iter()
            .filter(|t| t.kind == TensionKind::Semantic)
            .count()
    };
    // the queue: the state's tension set is built outside the timer
    let st = r.read();
    st.tensions().expect("warm tensions");
    out.push(measure_timed(
        &format!("review_requests_all_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            let all = st.review_requests().expect("review requests");
            let took = s.elapsed();
            assert!(!all.is_empty(), "the in-flight changes ask for reviews");
            took
        },
    ));
    out.push(measure_timed(
        &format!("review_next_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            let q = st
                .next_request(actor, &BTreeSet::new())
                .expect("next request")
                .expect("a request to take");
            let case = st.case_of(&q.key, &q.items).expect("case file");
            case_hash(&case);
            s.elapsed()
        },
    ));
    drop(st);
    // the request a submit run judges: the next one the reviewer may take, with its case hash,
    // the view of its change side and the submit's input (all read outside the timer)
    let next_req = |r: &Rdy| {
        let st = r.read();
        let q = st
            .next_request(actor, &BTreeSet::new())
            .expect("next request")
            .expect("a request to take");
        let hash = case_hash(&st.case_of(&q.key, &q.items).expect("case file"));
        let view = q
            .items
            .iter()
            .find_map(|i| match i.side {
                rdy_engine::tensions::SideRef::Change(c) => st
                    .inflight_set()
                    .expect("inflight set")
                    .views_of
                    .get(&c)
                    .and_then(|v| v.first().cloned()),
                _ => None,
            })
            .expect("a change side held by a view");
        let req = ReviewSubmitRequest {
            request: request_label(&q.key),
            case_hash: hash.to_string(),
            verdict: "tension".into(),
            citations: vec![CitationRequest {
                block: q.items[0].block.to_string(),
                note: "These two blocks cannot both hold.".into(),
            }],
            severity: Some("blocking".into()),
            reason: Some("The reviewer advises that this pair blocks a landing.".into()),
        };
        (q, view, req, semantic_held(&st))
    };
    // the read side of a lease-less submit, as the daemon runs it outside the writer: the request
    // found by its label (no lease and no settled pair hold it, so the queue is walked)
    {
        let (_, _, req, _) = next_req(r);
        let checked = CheckedSubmit::new(&reviewer, req).expect("a checked submit");
        let st = r.read();
        let leases = r.leases();
        out.push(measure_timed(
            &format!("review_submit_lookup_1k{sfx}"),
            runs.read,
            |_| {
                let s = Instant::now();
                st.find_request(&leases, &checked, now_ms())
                    .expect("the request is found");
                s.elapsed()
            },
        ));
    }
    // the verdict, as a reviewer that took the request with rdy_review_next submits it: the lease
    // is claimed outside the timer, so the submit finds the request from it; the timed part is the
    // submit (its write logs the moves) and the read of the set it carried
    let mut opened: Vec<(String, String)> = vec![];
    out.push(measure_timed(
        &format!("review_submit_1k{sfx}"),
        runs.incremental,
        |_| {
            let (q, view, req, before) = next_req(r);
            let pair = q
                .items
                .iter()
                .map(|i| (i.block.clone(), i.content))
                .collect();
            let owner = rdy_engine::semantic::lease::LeaseRegistry::local_owner();
            assert!(
                r.leases().claim(q.key, pair, owner, now_ms(), 600_000),
                "the request is free"
            );
            let builds = rdy_engine::tensions::set::full_builds();
            let s = Instant::now();
            let info = r.submit_verdict(&reviewer, req).expect("a verdict");
            let after = r.read();
            after.tensions().expect("tensions");
            let took = s.elapsed();
            assert_eq!(
                rdy_engine::tensions::set::full_builds(),
                builds,
                "the verdict carried the tension set"
            );
            assert_eq!(
                semantic_held(&after),
                before + 1,
                "the verdict opened one semantic tension"
            );
            opened.push((info.tension.expect("the opened tension"), view));
            took
        },
    ));
    // the verdict with no lease, as the daemon's writer runs it (`run_review_submit`): the request
    // is found on a read outside the timer (review_submit_lookup_1k times that); the timed part is
    // `submit_found` (it re-proves the pair on the writer; its write logs the moves) and the read
    // of the set
    out.push(measure_timed(
        &format!("review_submit_nolease_1k{sfx}"),
        runs.incremental,
        |_| {
            let (_, _, req, before) = next_req(r);
            let checked = CheckedSubmit::new(&reviewer, req).expect("a checked submit");
            let found = r
                .read()
                .find_request(&r.leases(), &checked, now_ms())
                .expect("the request is found");
            let builds = rdy_engine::tensions::set::full_builds();
            let s = Instant::now();
            r.submit_found(checked, found).expect("a verdict");
            let after = r.read();
            after.tensions().expect("tensions");
            let took = s.elapsed();
            assert_eq!(
                rdy_engine::tensions::set::full_builds(),
                builds,
                "the verdict carried the tension set"
            );
            assert_eq!(
                semantic_held(&after),
                before + 1,
                "the verdict opened one semantic tension"
            );
            took
        },
    ));
    // the acceptance: the view of the change the tension was advised on is proposed (untimed);
    // the timed part is the person's answer for that tension (its write logs the moves) and the
    // read of the set
    let mut next = opened.iter();
    out.push(measure_timed(
        &format!("review_accept_1k{sfx}"),
        runs.incremental,
        |_| {
            let (label, view) = next.next().expect("a tension a submit run opened");
            let p = r
                .propose(&human, view, "Perf review", None)
                .expect("propose the view");
            r.read().tensions().expect("tensions");
            let req = AcceptRequest {
                proposal: p.r#ref.clone(),
                advised_digest: p.advised_digest.clone().expect("an advised set"),
                tensions: vec![label.clone()],
                ..Default::default()
            };
            let builds = rdy_engine::tensions::set::full_builds();
            let s = Instant::now();
            let info: AcceptInfo = r
                .accept_advice(&human, &human.actor, req)
                .expect("an acceptance");
            let after = r.read();
            after.tensions().expect("tensions");
            let took = s.elapsed();
            assert_eq!(
                rdy_engine::tensions::set::full_builds(),
                builds,
                "the acceptance carried the tension set"
            );
            let accepted = &info.accepted[0].id;
            assert!(
                after.tensions().expect("tensions").iter().any(|t| {
                    &tension_label(&t.id) == accepted && t.severity == TensionSeverity::Blocking
                }),
                "the accepted tension blocks"
            );
            took
        },
    ));
    out.push(review_area(
        &format!("review_requests_sparse_area{sfx}"),
        runs,
        area.0,
        area.1,
    ));
}

/// The inbox ops (M2e2): one page of 200 entries, one run's in-flight changes, and one ack, with
/// `1k` in-flight changes in 20 views (the names say `1k` as in [`tier_inflight`]). Run right after
/// `tier_reviews`, on the same project. Outside every timer: `agent:perf-inbox` (run `perf-inbox`)
/// gets the subscription `subscribe` writes for a new session, then commits 20 one-op updates of
/// claims the in-flight views also update (each opens a tension, so the log holds the moves as
/// entries), and `agent:perf-other` posts `entries` intents on one block those changes write. The
/// changes and the intents stay in the project. The page holds the tension entries and the
/// intents, so it is at least `min(200, entries)` entries long, and cut at 200 with `more` when
/// `entries` is 200. The ack op moves the cursor one batch further each run.
fn tier_inbox(
    out: &mut Vec<Measure>,
    r: &mut Rdy,
    fx: &Fixture,
    sfx: &str,
    runs: &Runs,
    entries: usize,
) {
    use rdy_engine::inbox::read::MAX_ENTRIES;
    use rdy_store::inbox::{InboxCursor, InboxSub};
    let (actor, run) = ("agent:perf-inbox", "perf-inbox");
    let sub = InboxSub {
        actor: actor.into(),
        run: Some(run.into()),
        cursor: InboxCursor {
            at: r.read().seq(),
            skip: 0,
        },
        areas: vec![],
        role: "writer".into(),
    };
    r.put_subscription(&sub).expect("subscription");
    // the claims `inflight_views` updated are the first by id (besides the fixture's)
    let ids: Vec<BlockId> = {
        let canon = r.read().materialized(&Scope::Canon).expect("canon");
        let mut v: Vec<BlockId> = canon
            .iter()
            .filter(|b| b.block_type == "claim" && b.id != fx.claim)
            .map(|b| b.id.clone())
            .collect();
        v.sort();
        v
    };
    let changes = ids.len().min(INFLIGHT_VIEWS);
    assert!(changes > 0, "canon has claims the in-flight views update");
    let me = crate::tensions::ag(run);
    for id in ids.iter().take(changes) {
        crate::fixtures::write_as(
            r,
            &me,
            run,
            json!([{"op": "update", "id": id.to_string(), "body": format!("Inbox {id}.")}]),
        )
        .expect("an inbox write");
    }
    let other = crate::tensions::ag("perf-other");
    let block = ids[0].to_string();
    for i in 0..entries {
        r.intent_post(
            &other,
            None,
            None,
            std::slice::from_ref(&block),
            &format!("perf {i}"),
            None,
        )
        .expect("an intent");
    }
    // the batch ends past the subscription's cursor: the ack op moves the cursor to one more each run
    let ends: Vec<InboxCursor> = {
        let st = r.read();
        let mut ends = vec![];
        st.reader()
            .for_each_frame_from(sub.cursor.at, st.seq(), |_, kind, _, _, next| {
                if kind == rdy_store::kinds::BATCH_COMMIT {
                    ends.push(InboxCursor { at: next, skip: 0 });
                }
                Ok(())
            })
            .expect("walk the log");
        ends
    };
    assert!(
        ends.len() >= runs.incremental,
        "{} batches, wanted {}",
        ends.len(),
        runs.incremental
    );
    out.push(measure_timed(
        &format!("inbox_fetch_200_1k{sfx}"),
        runs.read,
        |_| {
            let st = r.read();
            // the lazy builds the page reads (the tension set, the in-flight scope) are warm
            // before the timer, so the first sample times the fetch alone
            st.tensions().expect("warm tensions");
            st.run_in_flight(actor, Some(run)).expect("warm in flight");
            let s = Instant::now();
            let page = st.inbox_page(&sub, None, usize::MAX).expect("inbox page");
            let took = s.elapsed();
            let held = page.entries.len();
            assert!(held <= MAX_ENTRIES, "{held} entries");
            assert!(
                held >= entries.min(MAX_ENTRIES),
                "{held} entries, wanted {}",
                entries.min(MAX_ENTRIES)
            );
            assert!(
                page.entries.iter().any(|e| e.event == "tension_opened"),
                "the page holds no tension_opened entry"
            );
            if entries >= MAX_ENTRIES {
                assert_eq!(held, MAX_ENTRIES);
                assert!(page.more, "the page is cut at 200 entries");
            }
            took
        },
    ));
    out.push(measure_timed(
        &format!("inbox_in_flight_1k{sfx}"),
        runs.read,
        |_| {
            let st = r.read();
            // warm the lazy builds it reads, so the first sample times the op alone
            st.tensions().expect("warm tensions");
            st.run_in_flight(actor, Some(run)).expect("warm in flight");
            let s = Instant::now();
            let held = st.run_in_flight(actor, Some(run)).expect("in flight");
            let took = s.elapsed();
            assert_eq!(held.changes.len(), changes, "the run's in-flight changes");
            took
        },
    ));
    let mut ends = ends.into_iter();
    out.push(measure_timed(
        &format!("inbox_ack_1k{sfx}"),
        runs.incremental,
        |_| {
            let next = ends.next().expect("a batch end");
            let s = Instant::now();
            let wrote = r.ack_inbox(actor, Some(run), next).expect("ack");
            let took = s.elapsed();
            assert!(wrote, "the ack moved the cursor");
            took
        },
    ));
}

/// `review_requests_sparse_area`'s fixture in the typical tier: docs of 20 claims outside any
/// area, and in-flight changes that edit the claims of a sparse area.
pub const SPARSE_AREA: (usize, usize) = (100, 50);
/// The same in the large tier.
pub const SPARSE_AREA_LARGE: (usize, usize) = (400, 100);

/// Every review request when in-flight changes write the blocks of an area that holds fewer than
/// 20 blocks (final review M5): the area rule then walks every doc for each such block. On a
/// project of its own, with the `rdy-qa` pack's areas: three docs under `payments` hold one claim
/// each (area `payments`), and `docs` docs of 20 claims each are in no area; all of it lands. Then `subjects`
/// changes, each in a view of its own, edit one of the three claims. The timed part is
/// `review_requests()` on a state whose tension set is built (outside the timer).
fn review_area(op: &str, runs: &Runs, docs: usize, subjects: usize) -> Measure {
    let (_dir, mut r) = crate::packs::qa_project();
    let w = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "folder", "id": "$f", "fields": {"name": "payments", "title": "Payments"}},
            {"op": "create", "type": "doc", "id": "$p0", "parent": "$f", "fields": {"name": "fees", "title": "Fees", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$p1", "parent": "$f", "fields": {"name": "refunds", "title": "Refunds", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$p2", "parent": "$f", "fields": {"name": "disputes", "title": "Disputes", "doc_type": "page"}},
            {"op": "create", "type": "claim", "id": "$c0", "parent": "$p0", "body": "Fees are monthly."},
            {"op": "create", "type": "claim", "id": "$c1", "parent": "$p1", "body": "Refunds take a week."},
            {"op": "create", "type": "claim", "id": "$c2", "parent": "$p2", "body": "Disputes go to support."}
        ]),
    )
    .expect("the payments doc");
    let claims: Vec<String> = (0..3)
        .map(|k| w.created.get(&format!("$c{k}")).expect("claim").to_string())
        .collect();
    for chunk in (0..docs).collect::<Vec<_>>().chunks(20) {
        let mut ops = vec![];
        for d in chunk {
            ops.push(
                json!({"op": "create", "type": "doc", "id": format!("$d{d}"),
                "fields": {"name": format!("notes-{d}"), "title": "Notes", "doc_type": "page"}}),
            );
            for k in 0..20 {
                ops.push(
                    json!({"op": "create", "type": "claim", "parent": format!("$d{d}"),
                    "body": format!("Note {k} of doc {d} holds.")}),
                );
            }
        }
        write(&mut r, "seed", serde_json::Value::Array(ops)).expect("the notes");
    }
    land(&mut r, "seed").expect("land the corpus");
    for i in 0..subjects {
        write(
            &mut r,
            &format!("area{i}"),
            json!([{"op": "update", "id": claims[i % 3], "body": format!("Fees change, take {i}.")}]),
        )
        .expect("an edit in the area");
    }
    let st = r.read();
    st.tensions().expect("warm tensions");
    measure_timed(op, runs.read, |_| {
        let s = Instant::now();
        let all = st.review_requests().expect("review requests");
        let took = s.elapsed();
        assert!(
            all.iter()
                .any(|q| q.rule == rdy_engine::semantic::candidates::Rule::Area),
            "the area rule pairs the claims"
        );
        took
    })
}

/// Edit landings under `tensions_canon_drift_deep`'s timed build.
pub const DRIFT_DEEP_LANDINGS: usize = 50;

/// The canon form of restatement drift against deep history (final review I2; the D-SES4J
/// budget check), on a project of its own: `blocks` prose blocks in one controlled-English
/// pattern (so they share phrases) and one long block that never changes (it holds the oldest
/// landing a restating block can have, so every edited block's history down to it is in
/// reach) land; then every pattern block is edited in each of [`DRIFT_DEEP_LANDINGS`] landings,
/// and a canon build follows each (as the writer builds the tension set after each landing).
/// Each run lands one more such edit (untimed); the timed part is the canon-scope build of the
/// tensions that follows, with the version steps kept across builds: it reads from the store
/// only the versions the last landing wrote.
fn drift_canon_deep(op: &str, runs: &Runs, blocks: usize) -> Measure {
    fn said(i: usize, round: usize) -> String {
        format!(
            "In this system, the queue {i} service checks the record {i} before it is used by the worker {i} in round {round}."
        )
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let mut r = Rdy::init(dir.path(), "rdy-standard").expect("init");
    let d = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "rules", "title": "Rules", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "prose", "parent": "$s",
             "body": "The weekly report lists every open incident with its owner and its status."}
        ]),
    )
    .expect("doc");
    let section = d.created.get("$s").expect("the section").to_string();
    let mut ids: Vec<String> = vec![];
    let bodies: Vec<String> = (0..blocks).map(|i| said(i, 0)).collect();
    for chunk in bodies.chunks(500) {
        let ops: Vec<serde_json::Value> = chunk
            .iter()
            .enumerate()
            .map(|(k, b)| {
                json!({"op": "create", "type": "prose", "id": format!("$b{k}"), "parent": section, "body": b})
            })
            .collect();
        let w = write(&mut r, "seed", serde_json::Value::Array(ops)).expect("prose");
        ids.extend(
            (0..chunk.len()).map(|k| w.created.get(&format!("$b{k}")).expect("id").to_string()),
        );
    }
    land(&mut r, "seed").expect("land the prose");
    let edit = |r: &mut Rdy, round: usize| {
        let ops: Vec<serde_json::Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!({"op": "update", "id": id, "body": said(i, round)}))
            .collect();
        let view = format!("deep{round}");
        write(r, &view, serde_json::Value::Array(ops)).expect("the edits");
        land(r, &view).expect("land the edits");
        r.read().canon_tensions_rebuilt().expect("canon tensions");
    };
    for round in 1..=DRIFT_DEEP_LANDINGS {
        edit(&mut r, round);
    }
    let mut round = DRIFT_DEEP_LANDINGS;
    measure_timed(op, runs.materialize_cold, |_| {
        round += 1;
        let ops: Vec<serde_json::Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!({"op": "update", "id": id, "body": said(i, round)}))
            .collect();
        let view = format!("deep{round}");
        write(&mut r, &view, serde_json::Value::Array(ops)).expect("the edits");
        land(&mut r, &view).expect("land the edits");
        let st = r.read();
        let reads = rdy_engine::canon_step_reads();
        let s = Instant::now();
        let set = st.canon_tensions_rebuilt().expect("canon tensions");
        let took = s.elapsed();
        std::hint::black_box(&set);
        let read = rdy_engine::canon_step_reads() - reads;
        assert!(
            read <= 2 * blocks as u64 + 2,
            "the build read {read} version steps for {blocks} edited blocks"
        );
        took
    })
}

/// The canon form of restatement drift (cc7; the D-SES4J canon budget), on a project of its own:
/// `blocks` prose blocks in one controlled-English pattern (so they share phrases) and 10 that
/// restate the first 10 land, in sections of at most [`DRIFT_SECTION`] blocks; then half of the
/// blocks are edited inside the shared phrases in a later landing. The timed part is the cold
/// canon-scope build of the tensions, as `tensions_canon`; it opens one drift per restating block.
fn drift_canon(op: &str, runs: &Runs, blocks: usize) -> Measure {
    fn said(i: usize, how: &str) -> String {
        format!(
            "In this system, the queue {i} service checks the record {i} before it is used by the worker {i} on every {how} request."
        )
    }
    const RESTATED: usize = 10;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut r = Rdy::init(dir.path(), "rdy-standard").expect("init");
    let d = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "rules", "title": "Rules", "doc_type": "page"}}
        ]),
    )
    .expect("doc");
    let doc = d.created.get("$d").expect("the doc").to_string();
    let mut ids: Vec<String> = vec![];
    let bodies: Vec<String> = (0..blocks)
        .map(|i| said(i, "single"))
        .chain((0..RESTATED).map(|i| format!("In short: {}", said(i, "single"))))
        .collect();
    // sections of at most DRIFT_SECTION blocks: O2 (M3e) refuses a landing whose neighbor walk
    // passes 1,000,000 visits (about K x N for K edited blocks in an N-block section); restatement
    // drift is project-wide, so the spread changes no drift
    for (n, chunk) in bodies.chunks(DRIFT_SECTION).enumerate() {
        let mut ops = vec![
            json!({"op": "create", "type": "section", "id": "$s", "parent": doc, "fields": {"title": format!("Rules {n}")}}),
        ];
        ops.extend(chunk.iter().enumerate().map(|(k, b)| {
            json!({"op": "create", "type": "prose", "id": format!("$b{k}"), "parent": "$s", "body": b})
        }));
        let w = write(&mut r, "seed", serde_json::Value::Array(ops)).expect("prose");
        ids.extend(
            (0..chunk.len()).map(|k| w.created.get(&format!("$b{k}")).expect("id").to_string()),
        );
    }
    assert_eq!(
        ids.len(),
        blocks + RESTATED,
        "the same prose blocks as in one section"
    );
    land(&mut r, "seed").expect("land the prose");
    let ops: Vec<serde_json::Value> = (0..blocks / 2)
        .map(|i| json!({"op": "update", "id": ids[i], "body": said(i, "double")}))
        .collect();
    write(&mut r, "edits", serde_json::Value::Array(ops)).expect("the edits");
    land(&mut r, "edits").expect("land the edits");
    measure_timed(op, runs.materialize_cold, |_| {
        let (found, took) = cold(&mut r, |r| {
            r.read()
                .canon_tensions_rebuilt()
                .expect("canon tensions")
                .iter()
                .filter(|t| t.kind == rdy_engine::tensions::TensionKind::RestatementDrift)
                .count()
        });
        assert_eq!(
            found,
            RESTATED.min(blocks / 2),
            "one drift per restating block"
        );
        took
    })
}

/// The most prose blocks in one section of `tensions_canon_drift`'s project (the M3e test spread).
const DRIFT_SECTION: usize = 100;

/// Intents and alternative sets ever made in the coordination ops' projects: none is ever
/// deleted (an intent expires at read time; a set is settled, not removed), so a swarm's count
/// grows for the project's lifetime.
const COORD_N: usize = 1000;

/// Open intents of another session on the written claim, beside the expired ones.
const COORD_OPEN_INTENTS: usize = 5;

/// A fresh small project (2 folders x 3 docs x 12 claims), landed, in `parent/<name>`.
fn coord_project(parent: &std::path::Path, name: &str) -> (std::path::PathBuf, Rdy, Fixture) {
    let proj = parent.join(name);
    std::fs::create_dir_all(&proj).expect("mkdir");
    let docs = testkit::generate_tree(&proj, 2, 3, 12);
    let mut r = Rdy::open(&proj).expect("open");
    land(&mut r, "work").expect("land work");
    let fx = fixture(&r, &docs);
    (proj, r, fx)
}

/// One `write_and_report` (the MCP and CLI write: consequences and intent notes included) of an
/// update of `claim` in view `view` by `s`.
fn reported_write(
    engine: &rdy_engine::engine::Local,
    s: &rdy_engine::Session,
    view: &str,
    claim: &BlockId,
    body: String,
) -> serde_json::Value {
    let (s, v) = (s.clone(), view.to_string());
    let ops =
        serde_json::from_value(json!([{"op": "update", "id": claim.to_string(), "body": body}]))
            .expect("ops");
    rdy_engine::consequence::write_and_report(engine, view, None, move |r| {
        r.write(
            &s,
            rdy_engine::WriteRequest {
                view: v,
                ops,
                justification: None,
                message: String::new(),
            },
        )
    })
    .expect("reported write")
}

/// The coordination records at scale (final-review fix round 1): a write (consequences and
/// intent notes) and a briefing in a project where `n` intents have expired and
/// [`COORD_OPEN_INTENTS`] are open, and a write in a project with `n` abandoned alternative sets.
/// Each runs on a fresh small project, so only the records it adds differ from a plain write or
/// briefing. Spec targets: the write and the read budgets.
fn tier_coord(out: &mut Vec<Measure>, parent: &std::path::Path, sfx: &str, runs: &Runs, n: usize) {
    let (_proj, mut r, fx) = coord_project(parent, "coord-intents");
    let a = crate::fixtures::agent("agent:a", Some("ra"));
    let claim = [fx.claim.to_string()];
    {
        // posted long ago with the shortest ttl: every one has expired at any real `now`
        let _clock = rdy_engine::pin_clock(1_000_000);
        for i in 0..n {
            r.intent_post(&a, None, None, &claim, &format!("old {i}"), Some(60_000))
                .expect("an intent that expires");
        }
    }
    for i in 0..COORD_OPEN_INTENTS {
        r.intent_post(&a, None, None, &claim, &format!("open {i}"), None)
            .expect("an open intent");
    }
    let engine = rdy_engine::engine::Local::new(r);
    let b = crate::fixtures::agent("agent:b", Some("rb"));
    out.push(measure_timed(
        &format!("write_expired_intents_1k{sfx}"),
        runs.write,
        |i| {
            let s = Instant::now();
            let v = reported_write(&engine, &b, "rb", &fx.claim, format!("Noted {i}."));
            let took = s.elapsed();
            assert_eq!(
                v["intents"].as_array().map(Vec::len),
                Some(COORD_OPEN_INTENTS),
                "the open intents only: {v}"
            );
            took
        },
    ));
    let st = rdy_engine::engine::Engine::read(&engine);
    let rb = Scope::View("rb".into());
    let cov = Coverage {
        ids: vec![fx.claim.to_string()],
        path: None,
    };
    st.brief(&rb, &cov, None).expect("warm the briefing");
    out.push(measure_timed(
        &format!("brief_expired_intents_1k{sfx}"),
        runs.read,
        |_| {
            let s = Instant::now();
            let brief = st.brief(&rb, &cov, None).expect("brief");
            let took = s.elapsed();
            assert_eq!(brief.inflight.intents.len(), COORD_OPEN_INTENTS);
            took
        },
    ));
    drop(st);
    drop(engine);

    let (_proj, mut r, fx) = coord_project(parent, "coord-alts");
    let o = crate::fixtures::agent("agent:o", Some("o"));
    for i in 0..n {
        let (p, q) = (format!("p{i}"), format!("q{i}"));
        for v in [&p, &q] {
            r.view_create(&writer(), v, None, false)
                .expect("a member view");
        }
        let members = [
            rdy_engine::alt::AltMemberInput {
                label: "p".into(),
                view: p,
            },
            rdy_engine::alt::AltMemberInput {
                label: "q".into(),
                view: q,
            },
        ];
        let set = r
            .alt_create(&o, &format!("old {i}"), None, &members)
            .expect("a set");
        r.alt_abandon(&o, &set.id, "superseded").expect("abandon");
    }
    assert!(r.read().coord_heads().open_alts.is_empty());
    let engine = rdy_engine::engine::Local::new(r);
    out.push(measure(
        &format!("write_settled_alts_1k{sfx}"),
        runs.write,
        |i| {
            reported_write(&engine, &b, "rb", &fx.claim, format!("Settled {i}."));
        },
    ));
    drop(engine);

    tier_coord_chosen(out, parent, sfx, runs, n);
}

/// msw20 (fix rounds 1 and 2): `n / 10` chosen alternative sets, each {w: w<i>, l: l<i>} chosen
/// for w, whose winner view wrote `n / 20` (at least 5) changes after the set was created, in a
/// fresh small project. The last `sets / 10` (at least 1) sets are heavy: before the set was
/// created, their loser view wrote the same number of new claims (bound to it: a long pre-set
/// chain); a third member j<i> joined with `alt_add` holding as many of its own (the joiner reads).
/// They come last, so few landings rebase their views. Every winner records a choice decision
/// (O17, D-JQD5X).
/// `open_chosen_alts_100` reopens the project: `CoordHeads::read` derives every chosen set's
/// bindings from history (each member's walk from its head back to the set's creation, and the
/// set built there). `propose_chosen_alts_100` proposes a view of the same number of changes plus
/// one loser change of a heavy set and a decision that refines that set's choice decision: the
/// gate checks each change against every settled set and folds the proposal's decisions.
fn tier_coord_chosen(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    runs: &Runs,
    n: usize,
) {
    let (sets, chain) = (n / 10, (n / 20).max(5));
    let heavy = (sets / 10).max(1);
    let (proj, mut r, fx) = coord_project(parent, "coord-chosen");
    let o = crate::fixtures::agent("agent:o", Some("o"));
    let claim = fx.claim.to_string();
    let section = fx.section.to_string();
    let edit = |r: &mut Rdy, view: &str, body: String| -> String {
        write(
            r,
            view,
            json!([{"op": "update", "id": claim, "body": body}]),
        )
        .expect("a member write")
        .change
    };
    let create = |r: &mut Rdy, view: &str, body: String| -> String {
        write(
            r,
            view,
            json!([{"op": "create", "type": "claim", "parent": section, "body": body}]),
        )
        .expect("a member claim")
        .change
    };
    let member = |label: &str, view: &str| rdy_engine::alt::AltMemberInput {
        label: label.into(),
        view: view.into(),
    };
    // (a loser change, the choice decision) of the last heavy set
    let mut release: Option<(String, String)> = None;
    for i in 0..sets {
        let is_heavy = i >= sets - heavy;
        let (w, l, j) = (format!("w{i}"), format!("l{i}"), format!("j{i}"));
        for v in [&w, &l] {
            r.view_create(&writer(), v, None, false)
                .expect("a member view");
        }
        let mut lost = vec![];
        if is_heavy {
            for k in 0..chain {
                lost.push(create(&mut r, &l, format!("Loser {i}.{k}.")));
                create(&mut r, &j, format!("Joiner {i}.{k}."));
            }
        }
        let set = r
            .alt_create(
                &o,
                &format!("chosen {i}"),
                None,
                &[member("w", &w), member("l", &l)],
            )
            .expect("a set");
        if is_heavy {
            r.alt_add(&o, &set.id, &member("j", &j)).expect("a joiner");
        }
        for k in 0..chain {
            edit(&mut r, &w, format!("Winner {i}.{k}."));
        }
        // O17 (D-JQD5X): every choosing version creates the decision of its considered
        // options; a heavy set's is the one a later proposal refines
        let made = r
            .decide(
                &writer(),
                &w,
                rdy_engine::DecisionInput {
                    parent: section.clone(),
                    statement: format!("Pick w{i}"),
                    ..Default::default()
                },
            )
            .expect("a choice decision")
            .created["$decision"]
            .clone();
        let decision = is_heavy.then_some(made);
        let pick = rdy_engine::alt::AltPick {
            set: set.id.clone(),
            chosen: "w".into(),
        };
        // F2: a version that lands the choice decision carries a summary, and the person
        // confirms its exceptions before the landing
        let summary = Some(crate::intake::TEST_SUMMARY);
        let p = r
            .propose_with(&writer(), &w, &w, None, summary, Some(&pick))
            .expect("a choosing proposal");
        crate::intake::confirm_before_landing(&mut r, &approver(), &p);
        r.land(&approver(), &p.id).expect("the choosing landing");
        if let (Some(d), Some(c)) = (decision, lost.first()) {
            release = Some((c.clone(), d));
        }
    }
    let (loser, decision) = release.expect("a heavy set");
    let mut source: Vec<String> = (0..chain)
        .map(|k| edit(&mut r, "ps", format!("Proposed {k}.")))
        .collect();
    source.push(loser);
    let st = r.read();
    let binds = &st.coord_heads().alt_binds;
    assert_eq!(
        binds.values().filter(|b| b.chosen.is_some()).count(),
        sets,
        "every set is chosen"
    );
    assert_eq!(
        binds.values().map(|b| b.bound.len()).sum::<usize>(),
        heavy * 2 * chain,
        "each heavy set binds its loser's and its joiner's changes"
    );
    drop(st);
    drop(r);
    out.push(measure(
        &format!("open_chosen_alts_100{sfx}"),
        runs.materialize_cold,
        |_| {
            let r = Rdy::open(&proj).expect("open");
            assert_eq!(r.read().coord_heads().alt_binds.len(), sets);
        },
    ));
    let mut r = Rdy::open(&proj).expect("open");
    // as the daemon does after `ready`: what moved while no rdy ran is logged here, outside the
    // timer, not by the first timed write (plan M2e2)
    r.reconcile_transitions().expect("reconcile");
    out.push(measure_timed(
        &format!("propose_chosen_alts_100{sfx}"),
        runs.write,
        |i| {
            let name = format!("pp{i}");
            r.view_include(&writer(), &name, &source)
                .expect("include the proposal's changes");
            r.decide(
                &writer(),
                &name,
                rdy_engine::DecisionInput {
                    parent: section.clone(),
                    statement: format!("Revisit {i}"),
                    refines: vec![decision.clone()],
                    ..Default::default()
                },
            )
            .expect("the release decision");
            let s = Instant::now();
            r.propose(&writer(), &name, &name, None)
                .expect("propose: the decision releases the loser change");
            s.elapsed()
        },
    ));
}

/// Ops in one `mcp_write_args` call: a doc, its section and 2,000 claims.
const MCP_CLAIMS: usize = 2000;

/// The arguments of one large `rdy_write` (about 9.2 MiB serialized): a doc `mw-<i>`, a section
/// and [`MCP_CLAIMS`] claims of 4,700 ASCII characters each, in view `mw`.
fn mcp_write_args(i: usize) -> serde_json::Map<String, serde_json::Value> {
    let body = "lorem ipsum dolor sit amet ".repeat(4700 / 27 + 1)[..4700].to_string();
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("mw-{i}"), "title": "MW", "doc_type": "page"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "S"}}),
    ];
    // each claim's body is its own (the run index and the claim index lead it): every run
    // writes into the same view `mw`, so a body that depended on `k` alone would duplicate
    // claim `k` of every earlier run. This op measures the ~9 MiB intake and parameter path,
    // not duplicate definitions
    ops.extend((0..MCP_CLAIMS).map(|k| {
        json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("{i}-{k} {body}")})
    }));
    match json!({"view": "mw", "ops": ops}) {
        serde_json::Value::Object(m) => m,
        _ => unreachable!("an object literal"),
    }
}

/// The MCP parameter path on one ~9 MiB `rdy_write` (the intake follow-up: parameters
/// deserialize from a `&Value`, and `rdy_write` clones every op): `parse_params` alone, then
/// parse plus the write, consequences included. Opens the project on its own handle; run last,
/// because its 6,000 blocks would move the ops before it.
fn tier_mcp(out: &mut Vec<Measure>, proj: &std::path::Path) {
    use rdy_mcp::params::parse_params;
    use rdy_mcp::tools::{McpState, WriteParams, rdy_session, rdy_write};
    let r = Rdy::open(proj).expect("open");
    let mut st = McpState::new(std::sync::Arc::new(rdy_engine::engine::Local::new(r)));
    rdy_session(
        &mut st,
        serde_json::from_value(json!({"actor": "agent:perf", "run": "mw", "role": "writer"}))
            .expect("session params"),
    )
    .expect("session");
    let size = serde_json::to_vec(&mcp_write_args(0))
        .expect("serialize")
        .len();
    assert!(size >= 9 * 1024 * 1024, "{size} bytes is not ~9 MiB");
    assert!(
        size < rdy_mcp::tools::MAX_REQUEST_BYTES,
        "{size} bytes is over the request limit"
    );
    out.push(measure_timed("mcp_params_9mib", 3, |i| {
        let args = mcp_write_args(i);
        let s = Instant::now();
        let p = parse_params::<WriteParams>("rdy_write", args).expect("parse");
        let took = s.elapsed();
        assert_eq!(p.ops.len(), MCP_CLAIMS + 2);
        took
    }));
    out.push(measure_timed("mcp_write_9mib", 3, |i| {
        let args = mcp_write_args(i);
        let s = Instant::now();
        let p = parse_params::<WriteParams>("rdy_write", args).expect("parse");
        rdy_write(&mut st, p).expect("rdy_write");
        s.elapsed()
    }));
}

/// The edit loop: a briefing over a doc, a write that cites a briefing (the check on, a hit) and a
/// write followed by its consequences. Run in a fresh view `eb` where the fixture's section is
/// `stable`, so every write there is checked against the registry. `sfx` as for [`tier_reads`].
fn tier_edit_loop(out: &mut Vec<Measure>, r: &mut Rdy, fx: &Fixture, sfx: &str, runs: &Runs) {
    let eb = Scope::View("eb".into());
    let (section, claim) = (fx.section.to_string(), fx.claim.to_string());
    // setup, untimed: the section stable in `eb`, a current briefing of it, a claim that
    // references the fixture's claim (it becomes suspect when that claim changes), the graph built
    let t0 = brief_of(r, &Scope::Canon, &[&fx.section]).base.token;
    write_cited(
        r,
        "eb",
        json!([{"op": "update", "id": section, "fields": {"lifecycle": "stable"}}]),
        Some(&t0),
    )
    .expect("make the section stable in eb");
    let ts = brief_of(r, &eb, &[&fx.section]).base.token;
    write_cited(
        r,
        "eb",
        json!([{"op": "create", "type": "claim", "parent": section, "body": format!("{{{{{claim}}}}}")}]),
        Some(&ts),
    )
    .expect("the referrer");
    r.read().graph(&eb).expect("graph");

    let cov = Coverage {
        ids: vec![],
        path: Some(fx.doc_path.clone()),
    };
    out.push(measure_timed(&format!("brief_doc{sfx}"), runs.read, |i| {
        write_cited(
            r,
            "eb",
            json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Briefed {i}.")}]),
            Some(&ts),
        )
        .expect("write for brief_doc");
        let s = Instant::now();
        let b = r.read().brief(&eb, &cov, None).expect("brief");
        b.register(&r.briefs());
        let took = s.elapsed();
        assert!(b.covers > 0);
        took
    }));
    out.push(measure(&format!("write_briefed{sfx}"), runs.write, |i| {
        write_cited(
            r,
            "eb",
            json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Cited {i}.")}]),
            Some(&ts),
        )
        .expect("write_briefed");
    }));
    out.push(measure_timed(
        &format!("write_consequences{sfx}"),
        runs.write,
        |i| {
            let tc = brief_of(r, &eb, &[&fx.claim]).base.token;
            let s = Instant::now();
            let w = write_cited(
                r,
                "eb",
                json!([{"op": "update", "id": claim, "body": format!("Changed {i}.")}]),
                Some(&tc),
            )
            .expect("write for consequences");
            let change: Hash = w.change.parse().expect("change hash");
            let cq = r
                .read()
                .consequences(&eb, &change, None)
                .expect("consequences");
            let took = s.elapsed();
            let suspects = cq
                .items
                .iter()
                .filter(|c| c.kind == ConsequenceKind::Suspect)
                .count();
            assert_eq!(suspects, 1, "the referrer from the setup: {cq:?}");
            took
        },
    ));
}

/// The code index: a full rebuild over a 2,000-commit, 400-file synthetic history whose commits
/// cite the fixture's claims, and a briefing of one file against the warm index. The project's
/// config and `.rdy/local.yaml` are put back afterwards, so later ops see them unchanged. Typical
/// tier only.
fn tier_code(out: &mut Vec<Measure>, r: &Rdy, fx: &Fixture, _dir: &std::path::Path) {
    use rdy_engine::code_index::{build, code_repos};
    // setup, untimed: the history, the link, the warm index
    let cite: Vec<String> = {
        let m = r.read().materialized(&Scope::Canon).expect("canon");
        m.children(Some(&fx.section))
            .iter()
            .take(50)
            .map(|b| b.id.to_string())
            .collect()
    };
    let g = crate::git_repo::GitRepo::synthetic(2000, 400, &cite);
    let config = r.root().join(".rdy.yaml");
    let saved = std::fs::read(&config).expect("read the project config");
    let local = r.root().join(".rdy").join("local.yaml");
    let saved_local = std::fs::read(&local).ok();
    g.link(r.root());
    let repo = code_repos(r.root()).expect("code_repos")[0].clone();
    r.read()
        .brief_code(&Scope::Canon, "src/f0.rs", None, None)
        .expect("warm brief_code");
    out.push(measure("code_index_build", 5, |_| {
        build(&repo).expect("build");
    }));
    out.push(measure("brief_code", 30, |_| {
        let b = r
            .read()
            .brief_code(&Scope::Canon, "src/f0.rs", None, None)
            .expect("brief_code");
        assert!(b.briefing.covers > 0);
    }));
    std::fs::write(&config, saved).expect("restore the project config");
    match saved_local {
        Some(bytes) => std::fs::write(&local, bytes).expect("restore .rdy/local.yaml"),
        None => std::fs::remove_file(&local).expect("remove the linked .rdy/local.yaml"),
    }
}

/// The working copy: the whole of canon projected as files (`wc_project_typical`), and the plan
/// of a commit that stages one edited doc file (`wc_plan_one_doc`). The checkout is written once
/// into a temporary directory, outside every timer; each plan run edits the first body in one
/// doc file, stages it and plans the commit. Typical tier only.
fn tier_wc(out: &mut Vec<Measure>, r: &Rdy, dir: &std::path::Path) {
    use rdy_engine::wc::files::checkout;
    use rdy_engine::wc::ignore::Ignore;
    use rdy_engine::wc::layout::{FileKind, read_tree};
    use rdy_engine::wc::plan::plan_commit;
    use rdy_engine::wc::state::{Place, WcState, stage_put};
    let st = r.read();
    out.push(measure("wc_project_typical", 10, |_| {
        let p = st.wc_project(&Scope::Canon, None).expect("project canon");
        assert!(!p.files.is_empty());
    }));
    // setup, untimed: a checkout, and the doc file to edit
    let root = dir.join("wc");
    std::fs::create_dir_all(&root).expect("mkdir");
    let place = Place::main(&root);
    let mut state = WcState::load(&place).expect("load the state");
    let pack = st.pack().clone();
    let tree = read_tree(&root, &Ignore::empty(), &pack);
    let proj = st.wc_project(&Scope::Canon, None).expect("project canon");
    checkout(&place, &mut state, &tree, &proj, false).expect("checkout");
    let file = proj
        .files
        .iter()
        .find(|f| f.kind == FileKind::Doc)
        .expect("a doc file");
    let mut entries: Vec<serde_yaml_ng::Value> =
        serde_yaml_ng::from_str(&file.text).expect("a doc file is a list");
    out.push(measure_timed("wc_plan_one_doc", 10, |i| {
        let entry = entries
            .iter_mut()
            .find_map(|e| e.get_mut("body"))
            .expect("an entry with a body");
        *entry = serde_yaml_ng::Value::String(format!("Edited in the working copy, run {i}."));
        let text = serde_yaml_ng::to_string(&entries).expect("yaml");
        let s = Instant::now();
        stage_put(&place, &file.path, text.as_bytes()).expect("stage");
        let plan = plan_commit(&place, &state, &pack).expect("plan the commit");
        let took = s.elapsed();
        assert!(!plan.ops.is_empty());
        took
    }));
}

fn tier_render(out: &mut Vec<Measure>, r: &Rdy, dir: &std::path::Path, sfx: &str, runs: usize) {
    out.push(measure(&format!("render{sfx}"), runs, |i| {
        let site = dir.join(format!("site{sfx}{i}"));
        rdy_render::render_site(&r.read(), &Scope::Canon, &site).expect("render");
    }));
}

/// `render_cold`: the full render of canon on a fresh handle each run, canon read outside the
/// timer, so the median holds what the first render after a start pays: the canon tensions the
/// disagreements page reads are found inside it (final review M2), and a whole tension build in
/// the render could not hide. `render` reuses one state, whose canon read is memoised after its
/// first run. Run with the project closed.
fn tier_render_cold(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    dir: &std::path::Path,
    sfx: &str,
    runs: usize,
) {
    out.push(measure_timed(&format!("render_cold{sfx}"), runs, |i| {
        let r = Rdy::open(proj).expect("open");
        let st = r.read();
        st.materialized(&Scope::Canon).expect("canon");
        let site = dir.join(format!("site_cold{sfx}{i}"));
        let s = Instant::now();
        rdy_render::render_site(&st, &Scope::Canon, &site).expect("render");
        s.elapsed()
    }));
}

/// `dump` and `load`: the whole project written as one dump, and a dump rebuilt into a new
/// directory (index build and `fsck` included). Run with the project closed. The dump is
/// written by a handle opened outside the timer; the loaded directory and the dump file are
/// removed outside it.
fn tier_dump(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
) {
    let r = Rdy::open(proj).expect("open");
    let mut len = 0;
    out.push(measure(&format!("dump{sfx}"), runs, |i| {
        let s = r
            .read()
            .dump(&parent.join(format!("d{sfx}-{i}.rdydump")))
            .expect("dump");
        len = s.bytes;
    }));
    eprintln!("dump{sfx}: {len} bytes");
    drop(r);
    out.push(measure_timed(&format!("load{sfx}"), runs, |i| {
        let file = parent.join(format!("d{sfx}-{i}.rdydump"));
        let target = parent.join(format!("l{sfx}-{i}"));
        let s = Instant::now();
        rdy_engine::load::load(&file, &target).expect("load");
        let t = s.elapsed();
        std::fs::remove_dir_all(&target).expect("remove the loaded directory");
        std::fs::remove_file(&file).expect("remove the dump");
        t
    }));
}

/// The ordinary batches an increment holds in `tier_dump_chain`: one write each.
const CHAIN_INCREMENT_BATCHES: usize = 100;

/// The bytes of the source log between `base` and `end`: what an export of that part reads from
/// the segment files, framing included.
fn log_span_bytes(
    proj: &std::path::Path,
    base: rdy_store::segment::Location,
    end: rdy_store::segment::Location,
) -> u64 {
    let dir = proj.join(".rdy/store/segments");
    (base.segment..=end.segment)
        .map(|id| {
            let to = if id == end.segment {
                end.offset
            } else {
                std::fs::metadata(rdy_store::segment::seg_path(&dir, id))
                    .expect("segment")
                    .len()
            };
            to - if id == base.segment { base.offset } else { 0 }
        })
        .sum()
}

/// A file handle that counts the bytes it hands out.
struct CountingFile {
    file: std::fs::File,
    read: u64,
}

impl std::io::Read for CountingFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for CountingFile {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.file.seek(to)
    }
}

/// The bytes an increment export reads from its predecessor file: the same two reads it makes,
/// the prelude and header (the format check), then the whole envelope (prelude, header and
/// trailer). The body between them is not read.
fn envelope_read_bytes(prev: &std::path::Path) -> u64 {
    let mut f = CountingFile {
        file: std::fs::File::open(prev).expect("open the predecessor"),
        read: 0,
    };
    rdy_store::dump::DumpReader::open(&mut f).expect("the predecessor opens");
    rdy_store::dump::read_envelope(&mut f).expect("the predecessor envelope");
    f.read
}

/// The bytes an increment export reads to check its predecessor `prev`, which ends at `base`,
/// before it moves any batch: the envelope of the file ([`envelope_read_bytes`]) and the walk
/// that finds the marker of its end, which reads the segment of `base` from offset zero up to
/// `base` (no earlier segment). This is read volume, not the size of the source: the walk
/// repeats on every export and does not grow with the new batches.
fn predecessor_check_bytes(prev: &std::path::Path, base: rdy_store::segment::Location) -> u64 {
    envelope_read_bytes(prev) + base.offset
}

/// The bytes an increment export `sum` of the project `proj` after the file `prev` reads beside
/// its project files: the new batches ([`log_span_bytes`]), the predecessor checks
/// ([`predecessor_check_bytes`]), and the walk that finds the marker of the increment's own end
/// batch, which reads the segment of the end from offset zero up to the end (no earlier
/// segment). Like the predecessor walk, it is read volume that repeats on every export.
fn increment_log_bytes(
    proj: &std::path::Path,
    prev: &std::path::Path,
    sum: &rdy_engine::dump::DumpSummary,
) -> u64 {
    log_span_bytes(proj, sum.base, sum.end)
        + predecessor_check_bytes(prev, sum.base)
        + sum.end.offset
}

/// One approved removal of `target`, through its durable completion: the request, its proposal
/// and the person's approval.
fn approved_removal(r: &mut Rdy, target: &BlockId) {
    use rdy_engine::redaction::RedactInput;
    let input = RedactInput {
        targets: vec![target.to_string()],
        reason_class: "secret".to_string(),
        reason: "perf: remove one block".to_string(),
        dry_run: false,
    };
    r.redact_in(&writer(), "redact", input)
        .expect("record the request");
    let prop = r
        .propose(
            &writer(),
            "redact",
            "Remove one block",
            Some(crate::intake::TEST_SUMMARY),
        )
        .expect("propose");
    r.land(&approver(), &prop.id).expect("land the removal");
}

/// What a chain operation prints beside its timing: the bytes it read and wrote, the source
/// batches and frames it moved and the carried spans it met.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChainFacts {
    read: u64,
    written: u64,
    batches: u64,
    frames: u64,
    /// The carried spans the loaded store still holds, and all it has.
    carried_held: u64,
    carried: u64,
}

impl ChainFacts {
    fn print(&self, op: &str) {
        eprintln!(
            "{op}: bytes read {}, bytes written {}, source batches {}, source frames {}, \
             carried spans {} ({} held)",
            self.read, self.written, self.batches, self.frames, self.carried, self.carried_held
        );
    }
}

/// The carried spans of the store at `proj`: how many it still holds, and how many in all.
fn carried_span_counts(proj: &std::path::Path) -> (u64, u64) {
    use rdy_store::closure::END_OF_LOG;
    let r = Rdy::open(proj).expect("open the loaded store");
    let reader = r.store().reader();
    let (mut held, mut all) = (0, 0);
    reader
        .visit_carried(END_OF_LOG, &mut |c| {
            let (h, removed) = reader.carried_counts(&c.record)?;
            held += h;
            all += h + removed;
            Ok(())
        })
        .expect("walk the carried records");
    (held, all)
}

/// `dump_increment`, `load_chain` and `load_chain_stop`: the costs of shipping a project in
/// pieces. One full file, an increment of exactly [`CHAIN_INCREMENT_BATCHES`] new sealed
/// batches after it, and a second increment that holds one approved removal of `target`, a
/// block the full file already holds. All three are built on a copy of the closed project
/// `proj` under `parent`, outside every timer, and removed again.
///
/// `dump_increment` times the export of the first increment (the write, the sync and the
/// placement); the file of its first run is kept for the loads. `load_chain` times a load of the
/// three files (the pre-pass, the ingest checks, the index build and `fsck`). `load_chain_stop`
/// times the same files up to the project's last landing before the copy was written: the
/// removal comes after it, so the load appends carried records. The stop is that landing, never a
/// time. The loaded directory and the files are removed outside the timers. Reported only: no
/// spec ceiling and no baseline.
fn tier_dump_chain(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    section: &BlockId,
    target: &BlockId,
    sfx: &str,
    runs: usize,
) -> Vec<ChainFacts> {
    use rdy_engine::dump::project_file_bytes;
    use rdy_engine::dump_stop::DumpStop;
    let work = parent.join(format!("dc{sfx}"));
    copy_project(proj, &work);
    let mut r = Rdy::open(&work).expect("open the copy");
    let stop = DumpStop::Landing(
        r.read()
            .canon_head()
            .expect("the project has a landing")
            .to_string(),
    );
    let section = section.to_string();
    let add = |r: &mut Rdy, i: usize| {
        write(
            r,
            "chain",
            json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Chain {i}.")}]),
        )
        .expect("chain write");
    };
    // the view exists before the full file, so its creation is not one of the batches
    add(&mut r, 0);
    let full = parent.join(format!("dc{sfx}-full.rdydump"));
    r.read().dump(&full).expect("full dump");
    for i in 1..=CHAIN_INCREMENT_BATCHES {
        add(&mut r, i);
    }
    let inc1 = parent.join(format!("dc{sfx}-inc1.rdydump"));
    let mut facts = None;
    out.push(measure_timed(&format!("dump_increment{sfx}"), runs, |i| {
        let to = parent.join(format!("dc{sfx}-inc1-{i}.rdydump"));
        let read0 = project_file_bytes();
        let s = Instant::now();
        let sum = r.read().dump_after_file(&full, &to).expect("increment");
        let took = s.elapsed();
        assert_eq!(sum.batches, CHAIN_INCREMENT_BATCHES as u64);
        if i == 0 {
            let read = project_file_bytes() - read0 + increment_log_bytes(&work, &full, &sum);
            facts = Some(ChainFacts {
                read,
                written: sum.bytes,
                batches: sum.batches,
                frames: sum.frames,
                carried_held: 0,
                carried: 0,
            });
            std::fs::rename(&to, &inc1).expect("keep the first increment");
        } else {
            std::fs::remove_file(&to).expect("remove the increment");
        }
        took
    }));
    let increment = facts.expect("one run");
    increment.print(&format!("dump_increment{sfx}"));
    let mut all = vec![increment];
    // after the first increment: one more write, then the approved removal of a block the full
    // file holds, and the second increment that carries them
    add(&mut r, CHAIN_INCREMENT_BATCHES + 1);
    approved_removal(&mut r, target);
    let inc2 = parent.join(format!("dc{sfx}-inc2.rdydump"));
    r.read()
        .dump_after_file(&inc1, &inc2)
        .expect("second increment");
    r.close().expect("close the copy");
    let files = vec![full.clone(), inc1.clone(), inc2.clone()];
    let file_bytes: u64 = files
        .iter()
        .map(|f| std::fs::metadata(f).expect("dump file").len())
        .sum();
    for (op, stop) in [("load_chain", None), ("load_chain_stop", Some(&stop))] {
        let mut facts = None;
        out.push(measure_timed(&format!("{op}{sfx}"), runs, |i| {
            let target = parent.join(format!("dc{sfx}-{op}-{i}"));
            let s = Instant::now();
            let sum = rdy_engine::load::load_chain(&files, &target, stop).expect("load the chain");
            let took = s.elapsed();
            if i == 0 {
                let carried = carried_span_counts(&target);
                facts = Some(ChainFacts {
                    read: file_bytes,
                    written: segment_bytes(&target),
                    batches: sum.batches,
                    frames: sum.frames,
                    carried_held: carried.0,
                    carried: carried.1,
                });
                assert_eq!(sum.chain.len(), files.len());
                assert_eq!(sum.stopped_at.is_some(), stop.is_some());
            }
            std::fs::remove_dir_all(&target).expect("remove the loaded directory");
            took
        }));
        let loaded = facts.expect("one run");
        loaded.print(&format!("{op}{sfx}"));
        all.push(loaded);
    }
    for f in &files {
        std::fs::remove_file(f).expect("remove the dump");
    }
    std::fs::remove_dir_all(&work).expect("remove the copy");
    all
}

/// The bytes of the log's segment files: what a full scan of the log reads, framing included.
fn segment_bytes(proj: &std::path::Path) -> u64 {
    std::fs::read_dir(proj.join(".rdy/store/segments"))
        .expect("segments")
        .map(|e| e.expect("entry").metadata().expect("metadata").len())
        .sum()
}

/// The frames the redaction scanner walks: every frame of the log up to the published end, batch
/// markers included (the scanner's counting domain, and the one `segment_bytes` sums). Counted
/// with the scanner's own record walker; `verify_report().frames` leaves the markers out.
fn scan_frame_count(r: &Rdy) -> u64 {
    let origin = rdy_store::segment::Location {
        segment: 0,
        offset: 0,
    };
    let mut n: u64 = 0;
    r.store()
        .reader()
        .for_each_record_from(origin, r.read().seq(), |_, _, _| {
            n += 1;
            Ok(())
        })
        .expect("walk the log");
    n
}

/// `redaction_report`, `redaction_land`, `redaction_open` and `redaction_dump`: the cost of
/// removing every version of block `target` (plan Redaction, Task 16; D-6B1W1, D-3M81W). Each
/// run works on its own copy of the closed project `proj`, made under `parent` and removed
/// again, so the project (and every other tier that reads it) never loses content. Reported
/// only: no spec ceiling and no baseline (D-PACK3, O14).
///
/// Per run, outside every timer: the copy, the handle, the recorded request and its proposal
/// (before `redaction_land`), the completed removal (before `redaction_open` and
/// `redaction_dump`) and the removal of the copy. `redaction_land` times the person's approval
/// through the erasure and its publication. The scanned frames and bytes, and the dropped frames
/// and bytes, go to the ledger beside the raw results.
fn tier_redaction(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    target: &BlockId,
    sfx: &str,
    runs: usize,
) {
    use rdy_engine::redaction::RedactInput;
    let input = RedactInput {
        targets: vec![target.to_string()],
        reason_class: "secret".to_string(),
        reason: "perf: remove one block".to_string(),
        dry_run: false,
    };
    let mut t: [Vec<Duration>; 4] = Default::default();
    for i in 0..runs {
        let work = parent.join(format!("rx{sfx}-{i}"));
        copy_project(proj, &work);
        let scanned_bytes = segment_bytes(&work);
        let mut r = Rdy::open(&work).expect("open the copy");
        let scanned_frames = scan_frame_count(&r);
        // the complete report
        let s = Instant::now();
        let report = r.read().redaction_report(&input).expect("report");
        t[0].push(s.elapsed());
        // the recorded request and its proposal, then the approval through the erasure
        r.redact_in(&writer(), "redact", input.clone())
            .expect("record the request");
        let prop = r
            .propose(
                &writer(),
                "redact",
                "Remove one block",
                Some(crate::intake::TEST_SUMMARY),
            )
            .expect("propose");
        let s = Instant::now();
        r.land(&approver(), &prop.id).expect("land the removal");
        t[1].push(s.elapsed());
        let dropped = r
            .store()
            .verify_report()
            .expect("verify")
            .redaction
            .expect("the removal is active");
        eprintln!(
            "redaction{sfx}: scanned {scanned_frames} frames, {scanned_bytes} bytes; \
             report names {} frames, {} bytes; dropped {} frames, {} bytes",
            report.drop_frames, report.drop_bytes, dropped.frames, dropped.bytes
        );
        drop(r);
        // a store after content removal: opened and read once
        let s = Instant::now();
        let r = Rdy::open(&work).expect("open the redacted copy");
        r.read().materialized(&Scope::Canon).expect("canon");
        t[2].push(s.elapsed());
        // a dump with removed payload records
        let file = parent.join(format!("rx{sfx}-{i}.rdydump"));
        let s = Instant::now();
        r.read().dump(&file).expect("dump");
        t[3].push(s.elapsed());
        drop(r);
        std::fs::remove_file(&file).expect("remove the dump");
        std::fs::remove_dir_all(&work).expect("remove the copy");
    }
    for (name, times) in [
        "redaction_report",
        "redaction_land",
        "redaction_open",
        "redaction_dump",
    ]
    .into_iter()
    .zip(t)
    {
        let mut times = times.into_iter();
        out.push(measure_timed(&format!("{name}{sfx}"), runs, |_| {
            times.next().expect("one time per run")
        }));
    }
}

/// `export_md`, `export_html` and `export_pdf`: canon printed whole at a new path (D-9QV85). Run
/// with the project closed. The handle is opened outside the timer; each output (a tree for
/// Markdown, a file for the others) is removed outside it.
fn tier_export(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    runs: usize,
) {
    use rdy_render::print::{Format, export};
    let r = Rdy::open(proj).expect("open");
    for (name, format, ext) in [
        ("export_md", Format::Md, "md"),
        ("export_html", Format::Html, "html"),
        ("export_pdf", Format::Pdf, "pdf"),
    ] {
        out.push(measure_timed(name, runs, |i| {
            let to = parent.join(format!("{name}-{i}.{ext}"));
            let s = Instant::now();
            export(&r.read(), &Scope::Canon, &to, format, None).expect("export");
            let t = s.elapsed();
            if to.is_dir() {
                std::fs::remove_dir_all(&to).expect("remove the exported tree");
            } else {
                std::fs::remove_file(&to).expect("remove the exported file");
            }
            t
        }));
    }
}

/// `clone`: the project cloned from its open state into a new directory, with the index build,
/// the origin and `fsck` (D-9QV85). The handle is opened outside the timer; the clone is removed
/// outside it.
fn tier_clone(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
) {
    use rdy_engine::clone::{CloneSource, clone};
    let r = Rdy::open(proj).expect("open");
    out.push(measure_timed(&format!("clone{sfx}"), runs, |i| {
        let target = parent.join(format!("c{sfx}-{i}"));
        let s = Instant::now();
        clone(CloneSource::State(&r.read()), &target, false).expect("clone");
        let t = s.elapsed();
        std::fs::remove_dir_all(&target).expect("remove the clone");
        t
    }));
}

/// `sync_pull_one_landing` and `sync_pull_no_change`: [`crate::sync_hub::pull_probe_run`] serves
/// the project dump at `dump` from a loopback hub, clones it and times `rdy pull` through the
/// library: after one new landing on the hub each run, then with nothing new. The load, the
/// clone and the hub's landings are outside the times. [`crate::sync_perf`] measures both rows
/// on the frozen full dump of the sync rows. Recorded, with no ceiling (D-PACK3).
pub(crate) fn tier_sync_pull_one(
    out: &mut Vec<Measure>,
    dump: &std::path::Path,
    runs: usize,
) -> Result<(), String> {
    use crate::sync_hub::{PullProbeMode, pull_probe_run};
    let landed = pull_probe_run(dump, runs, PullProbeMode::OneLanding)?;
    out.push(measure_timed("sync_pull_one_landing", runs, |i| {
        landed[i].total
    }));
    let unchanged = pull_probe_run(dump, runs, PullProbeMode::NoChange)?;
    out.push(measure_timed("sync_pull_no_change", runs, |i| {
        unchanged[i].total
    }));
    Ok(())
}

/// The profile key of the publication ops' fixtures.
const PUBLICATION_KEY: &str = "perf-pub";

/// The most ids the benchmark profile selects: the profile type's own limit
/// (`rdy_schema::publication::MAX_SELECT_IDS`).
const PUBLICATION_SELECT_CAP: usize = 1024;

/// Creates and lands, in `view`, an admin doc holding one org profile that selects `select`, and
/// returns nothing: the profile is read back by its key. Org is the benchmark audience (F4).
fn land_org_profile(r: &mut Rdy, view: &str, key: &str, select: &[String]) {
    write(
        r,
        view,
        json!([
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "pub-admin", "title": "Publication admin", "doc_type": "page"}},
            {"op": "create", "type": "publication_profile", "id": "$pf", "parent": "$admin",
             "fields": {"key": key, "title": "Perf publication", "audience": "org", "select": select}}
        ]),
    )
    .expect("write the profile");
    land(r, view).expect("land the profile");
}

/// The comparison fixture of `publication_diff`: a project with one folder and two docs, a
/// profile that selects the folder, then a landing that changes the first doc's first prose block
/// and adds a third doc under the folder. Returns the selection before and after. The project is
/// removed before this returns; both selections are in memory.
fn publication_diff_fixture(
    parent: &std::path::Path,
) -> (
    rdy_engine::publication::Resolved,
    rdy_engine::publication::Resolved,
) {
    use rdy_engine::publication::resolve;
    let dir = parent.join("pubdiff");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut r = Rdy::init(&dir, "rdy-standard").expect("init");
    let doc_ops = |tag: &str, parent: &str| {
        json!([
            {"op": "create", "type": "doc", "id": format!("${tag}"), "parent": parent,
             "fields": {"name": format!("doc-{tag}"), "title": format!("Doc {tag}"), "doc_type": "page"}},
            {"op": "create", "type": "section", "id": format!("${tag}s"), "parent": format!("${tag}"),
             "fields": {"title": "Notes"}},
            {"op": "create", "type": "claim", "id": format!("${tag}c"), "parent": format!("${tag}s"),
             "body": format!("Prose of doc {tag}.")}
        ])
    };
    let made = write(
        &mut r,
        "pd0",
        json!([{"op": "create", "type": "folder", "id": "$f", "fields": {"name": "pub-area"}}]),
    )
    .expect("write the folder");
    let folder = made.created["$f"].clone();
    let mut ops = vec![];
    for tag in ["a", "b"] {
        ops.extend(doc_ops(tag, &folder).as_array().expect("ops").clone());
    }
    let made = write(&mut r, "pd0", json!(ops)).expect("write the docs");
    let claim = made.created["$ac"].clone();
    land(&mut r, "pd0").expect("land the docs");
    land_org_profile(
        &mut r,
        "pd1",
        PUBLICATION_KEY,
        std::slice::from_ref(&folder),
    );
    let before = resolve(&r.read(), &Scope::Canon, PUBLICATION_KEY).expect("resolve before");
    let mut ops = vec![json!({"op": "update", "id": claim, "body": "Prose of doc a, revised."})];
    ops.extend(doc_ops("c", &folder).as_array().expect("ops").clone());
    write(&mut r, "pd2", json!(ops)).expect("write the candidate");
    land(&mut r, "pd2").expect("land the candidate");
    let after = resolve(&r.read(), &Scope::Canon, PUBLICATION_KEY).expect("resolve after");
    assert_eq!(before.docs.len(), 2, "two selected docs before");
    assert_eq!(after.docs.len(), 3, "three selected docs after");
    drop(r);
    std::fs::remove_dir_all(&dir).expect("remove the comparison fixture");
    (before, after)
}

/// The publication ops (D-0VCQ5, D-5CVWB), none with a ceiling. `proj` is closed. A copy
/// of it gets an org profile that selects the first half of its doc ids in sorted order, rounded
/// up and capped at [`PUBLICATION_SELECT_CAP`]; the profile is created and landed, and the copy's
/// handle opened and warmed, outside every timer. The copy is removed before this returns.
///
/// - `publication_resolve`: `publication::resolve` of the profile against the warm state, not
///   cached, so each run resolves and checks references afresh. No store is opened in the timer.
/// - `publication_diff`: `publication::disclosure_diff` of two selections resolved beforehand in
///   a small fixture (see [`publication_diff_fixture`]). Only the comparison is timed.
/// - `render_profile`, `export_profile_md`, `export_profile_html`, `export_profile_pdf`: the
///   profile's static site and prints at a fresh path, with resolution, check, model build and
///   final placement inside the timer. Each output is removed outside it.
fn tier_publication(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    runs: usize,
) {
    use rdy_engine::publication::{disclosure_diff, resolve};
    use rdy_render::print::{Format, export_profile};
    let copy = parent.join("p-pub");
    copy_project(proj, &copy);
    let mut r = Rdy::open(&copy).expect("open the copy");
    let m = r.read().materialized(&Scope::Canon).expect("canon");
    let mut docs: Vec<BlockId> = m
        .iter()
        .filter(|b| b.block_type == rdy_model::tree::DOC)
        .map(|b| b.id.clone())
        .collect();
    docs.sort();
    drop(m);
    let take = docs.len().div_ceil(2).min(PUBLICATION_SELECT_CAP);
    let select: Vec<String> = docs[..take].iter().map(ToString::to_string).collect();
    land_org_profile(&mut r, "pubp", PUBLICATION_KEY, &select);

    let st = r.read();
    st.materialized(&Scope::Canon).expect("warm");
    let first = resolve(&st, &Scope::Canon, PUBLICATION_KEY).expect("resolve the profile");
    assert_eq!(first.docs.len(), take, "the profile selects the first half");
    drop(first);
    out.push(measure("publication_resolve", runs, |_| {
        let got = resolve(&st, &Scope::Canon, PUBLICATION_KEY).expect("resolve");
        std::hint::black_box(got);
    }));

    let (before, after) = publication_diff_fixture(parent);
    let first = disclosure_diff(&before, &after).expect("compare");
    assert_eq!(first.added_docs.len(), 1, "one doc is added");
    assert_eq!(first.changed_docs.len(), 1, "one doc changed");
    out.push(measure("publication_diff", runs, |_| {
        let got = disclosure_diff(&before, &after).expect("compare");
        std::hint::black_box(got);
    }));

    let remove = |to: &std::path::Path| {
        if to.is_dir() {
            std::fs::remove_dir_all(to).expect("remove the output tree");
        } else {
            std::fs::remove_file(to).expect("remove the output file");
        }
    };
    out.push(measure_timed("render_profile", runs, |i| {
        let to = parent.join(format!("render_profile-{i}"));
        let s = Instant::now();
        rdy_render::render_profile_site(&st, "canon", PUBLICATION_KEY, &to).expect("render");
        let t = s.elapsed();
        remove(&to);
        t
    }));
    for (name, format, ext) in [
        ("export_profile_md", Format::Md, "md"),
        ("export_profile_html", Format::Html, "html"),
        ("export_profile_pdf", Format::Pdf, "pdf"),
    ] {
        out.push(measure_timed(name, runs, |i| {
            let to = parent.join(format!("{name}-{i}.{ext}"));
            let s = Instant::now();
            export_profile(&st, "canon", PUBLICATION_KEY, &to, format, None).expect("export");
            let t = s.elapsed();
            remove(&to);
            t
        }));
    }
    drop(st);
    drop(r);
    std::fs::remove_dir_all(&copy).expect("remove the copy");
}

/// The tag the publication cost ops render from.
const PUBLICATION_COST_TAG: &str = "v0.2.0";

/// The publication cost ops (hub tb-G28CM, core tb-A4DAV), in the order [`publication_costs`]
/// measures them. None has a ceiling.
const PUBLICATION_COST_OPS: [&str; 5] = [
    "publication_manifest",
    "render_stream_site",
    "render_stream_markdown",
    "render_stream_techdocs",
    "render_one_page",
];

/// What one publication cost op produced, for the ledger: its output's file count, bytes and
/// hash. Every run of an op must give the same facts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PublicationCost {
    op: String,
    files: u64,
    bytes: u64,
    hash: Hash,
}

/// The facts of an artifact's manifest: files, bytes and the manifest hash.
fn manifest_cost(
    op: String,
    manifest: &rdy_engine::publication_manifest::Manifest,
) -> PublicationCost {
    use rdy_engine::publication_manifest::{MANIFEST_RECIPE, manifest_hash};
    PublicationCost {
        op,
        files: manifest.files.len() as u64,
        bytes: manifest.files.iter().map(|e| e.size).sum(),
        hash: manifest_hash(manifest, MANIFEST_RECIPE).expect("hash the manifest"),
    }
}

/// The page whose body the one-page op renders: the first doc page of `files`, a `.html` file in
/// a folder that is not a folder's index page.
fn first_doc_page(files: &BTreeMap<String, Vec<u8>>) -> String {
    files
        .keys()
        .find(|p| {
            p.ends_with(".html")
                && !p.starts_with("go/")
                && p.split('/').count() == 2
                && !p.ends_with("/index.html")
        })
        .expect("the publication has a doc page")
        .clone()
}

/// The publication stream-render and recipe ops, all reported with no ceiling. `proj` is closed.
/// A copy of it gets an org profile that selects the first half of its doc ids in sorted order,
/// rounded up and capped at [`PUBLICATION_SELECT_CAP`], and a tag; the profile and tag, the
/// copy's handle, the captured inputs, the tag's history stream, the three render requests, the
/// directly built site and the selected page are all made outside every timer. The copy is
/// removed before this returns. Returns the measures and, in the same order, the output facts of
/// the ledger; every run of an op must give the same facts.
///
/// - `publication_manifest`: the manifest hash (recipe 1, after validation) of the built site's
///   manifest.
/// - `render_stream_site`, `render_stream_markdown`, `render_stream_techdocs`: one render
///   request (`rdy_render::process::run`) over the prelude and the stream, to a sink. It
///   includes the stream's copy to its scratch file, its check, the materialization, the build,
///   the output check and the packet; not the project open and not a subprocess start.
/// - `render_one_page`: `render_publication_page` of one doc page against the warm state.
fn publication_costs(
    proj: &std::path::Path,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
) -> (Vec<Measure>, Vec<PublicationCost>) {
    use rdy_engine::publication::ReadPublicationSource;
    use rdy_engine::publication_manifest::{MANIFEST_RECIPE, manifest_hash};
    use rdy_render::process::{ProcessSummary, RenderFormat, run, write_request_prelude};
    use rdy_render::render_input::capture_inputs;
    use rdy_render::{build_publication, render_publication_page};
    let copy = parent.join(format!("p-pubcost{sfx}"));
    copy_project(proj, &copy);
    let mut r = Rdy::open(&copy).expect("open the copy");
    let m = r.read().materialized(&Scope::Canon).expect("canon");
    let mut docs: Vec<BlockId> = m
        .iter()
        .filter(|b| b.block_type == rdy_model::tree::DOC)
        .map(|b| b.id.clone())
        .collect();
    docs.sort();
    drop(m);
    let take = docs.len().div_ceil(2).min(PUBLICATION_SELECT_CAP);
    let select: Vec<String> = docs[..take].iter().map(ToString::to_string).collect();
    land_org_profile(&mut r, "pubc", PUBLICATION_KEY, &select);
    r.tag(&approver(), PUBLICATION_COST_TAG, None, None)
        .expect("tag the profile's state");
    let tag = r
        .store()
        .tags()
        .expect("tags")
        .into_iter()
        .find(|(n, _, _)| n == PUBLICATION_COST_TAG)
        .expect("the tag")
        .1;
    let landing = r.store().read_tag(&tag).expect("read the tag").landing;

    let read = r.read();
    let scope = Scope::At(landing);
    let canon = read.materialized(&Scope::Canon).expect("canon");
    let profile = canon
        .iter()
        .find(|b| b.block_type == rdy_schema::publication::PROFILE_TYPE)
        .expect("the profile")
        .id
        .to_string();
    drop(canon);
    let inputs = capture_inputs(&read, &scope).expect("capture the inputs");
    let mut stream = Vec::new();
    rdy_engine::stream_export::write(&read, tag, &BTreeSet::new(), &mut stream)
        .expect("write the tag stream");
    let request = |format: RenderFormat| {
        let mut bytes = Vec::new();
        write_request_prelude(&profile, format, &inputs, &mut bytes).expect("the prelude");
        bytes.extend_from_slice(&stream);
        bytes
    };
    let source = ReadPublicationSource::with_settings(
        &read,
        &inputs.pack,
        &inputs.title,
        inputs.description.as_deref(),
    );
    let tagged = read.materialized(&scope).expect("the tagged state");
    let site = build_publication(
        &source,
        &tagged,
        PUBLICATION_COST_TAG,
        false,
        &profile,
        &inputs,
    )
    .expect("build the site");
    let page = first_doc_page(&site.files);

    let mut measures = vec![];
    let mut costs = vec![];
    let name = |i: usize| format!("{}{sfx}", PUBLICATION_COST_OPS[i]);

    assert_eq!(
        manifest_hash(&site.manifest, MANIFEST_RECIPE).expect("hash"),
        site.manifest_hash,
        "the built site's hash is its manifest's"
    );
    measures.push(measure(&name(0), runs, |_| {
        let got = manifest_hash(&site.manifest, MANIFEST_RECIPE).expect("hash");
        std::hint::black_box(got);
    }));
    costs.push(manifest_cost(name(0), &site.manifest));

    for (i, format) in [
        (1, RenderFormat::Site),
        (2, RenderFormat::Markdown),
        (3, RenderFormat::Techdocs),
    ] {
        let bytes = request(format);
        let mut got: Vec<ProcessSummary> = vec![];
        measures.push(measure(&name(i), runs, |_| {
            got.push(run(bytes.as_slice(), std::io::sink()).expect("render from the stream"));
        }));
        assert!(got.windows(2).all(|w| w[0] == w[1]), "{}: {got:?}", name(i));
        let s = got.swap_remove(0);
        costs.push(PublicationCost {
            op: name(i),
            files: u64::from(s.files),
            bytes: s.bytes,
            hash: s.manifest_hash,
        });
    }

    let mut pages: Vec<rdy_render::RenderedPage> = vec![];
    measures.push(measure(&name(4), runs, |_| {
        pages.push(
            render_publication_page(
                &source,
                &tagged,
                PUBLICATION_COST_TAG,
                false,
                &profile,
                &inputs,
                &page,
            )
            .expect("render the page"),
        );
    }));
    let first = &pages[0];
    assert!(pages.iter().all(|p| p == first), "{}: runs differ", name(4));
    assert!(
        first.html == site.files[&page],
        "the page is the site's page"
    );
    costs.push(manifest_cost(name(4), &first.manifest));

    drop(pages);
    drop(site);
    drop(tagged);
    drop(read);
    drop(r);
    std::fs::remove_dir_all(&copy).expect("remove the copy");
    (measures, costs)
}

/// Items of each kind in the change-plan tier: 300 confirm items, 300 suspect accepted
/// decisions and 300 reflects blocks (D-4JMPH, D-EJBPD, D-01QX5).
const PLAN_N: usize = 300;

/// The change-plan ops, in the order the report lists them.
const PLAN_OPS: [&str; 5] = [
    "plan_read",
    "plan_answer_300",
    "plan_seal",
    "reaffirm_300",
    "reflects_suspects",
];

/// What the change-plan tier printed beside its timings, for the first run of each op.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PlanFacts {
    /// Items in the read plan (all five kinds, every state).
    items: usize,
    /// Distinct code files the plan's code items name.
    code_files: usize,
    /// Answers the answer call recorded.
    answers: usize,
    /// Items the landing sealed.
    sealed: usize,
    /// Decisions the bulk write re-affirmed.
    members: usize,
    /// Reflects blocks the read found changed in the checkout.
    reflects: usize,
    /// Matched files the changed reflects blocks name.
    matched_files: usize,
}

/// A view of its own, pinned so no landing rebases it, holding `ops`.
fn plan_view(r: &mut Rdy, name: &str, ops: serde_json::Value) {
    r.view_create(&writer(), name, None, true)
        .expect("create the view");
    write(r, name, ops).expect("write the view");
}

/// The ids of the open confirm items in the plan of `view`.
fn open_confirm_items(r: &Rdy, view: &str) -> Vec<String> {
    use rdy_engine::plan::{ItemState, PlanRow};
    r.read()
        .view_plan(view)
        .expect("read the plan")
        .items
        .into_iter()
        .filter_map(|row| match row {
            PlanRow::Live(i)
                if i.kind == rdy_model::plan::PlanKind::Confirm && i.state == ItemState::Open =>
            {
                Some(i.id)
            }
            _ => None,
        })
        .collect()
}

/// The answers that confirm each of `items`.
fn confirm_answers(items: &[String]) -> Vec<rdy_engine::plan::PlanAnswerInput> {
    items
        .iter()
        .map(|i| rdy_engine::plan::PlanAnswerInput {
            item: i.clone(),
            act: rdy_model::plan::PlanAct::Confirm,
            reason: Some("it still holds".into()),
        })
        .collect()
}

/// The change-plan and re-affirmation ops (D-4JMPH, D-EJBPD, D-01QX5; tb-A4DAV puts timing in
/// perf): `plan_read`, `plan_answer_300`, `plan_seal`, `reaffirm_300` and `reflects_suspects`.
/// Reported with no spec target. All five run on a copy of the closed project at `proj`, made
/// and removed outside every timer. Outside the timers the copy gets: `n` claims that reference
/// one claim (so changing it owes `n` confirm items); `n` accepted decisions that use one term;
/// `n` claims that reflect `src/*.rs` of a small local Git checkout; and one commit in that
/// checkout after the reflects blocks recorded it. Another commit, before them, cites the
/// changed claim, so its plan has one code item. The checkout is linked from the copy only; no
/// Git command reaches a network. Each writing sample starts from a view of its own, prepared
/// outside the timer. `sfx` is empty for the typical tier and [`LARGE_SUFFIX`] for the large one;
/// `read_runs` is the run count of the two reads.
fn tier_change_plan(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    sfx: &str,
    runs: &Runs,
    read_runs: usize,
    n: usize,
) -> PlanFacts {
    use rdy_engine::DecisionInput;
    use rdy_engine::plan::{PLAN_MAX_TOKENS, PlanQuery, PlanRow};
    let copy = parent.join(format!("p-plan{sfx}"));
    copy_project(proj, &copy);
    let mut r = Rdy::open(&copy).expect("open the copy");
    // as the daemon does after `ready`, outside every timer (plan M2e2)
    r.reconcile_transitions().expect("reconcile");

    // the claims: A, the term T and n claims that reference A
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "plan-perf", "title": "Plan perf", "doc_type": "constraints"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}),
        json!({"op": "create", "type": "term", "id": "$t", "parent": "$s", "fields": {"name": "PlanLedger"}, "body": "Balances."}),
        json!({"op": "create", "type": "claim", "id": "$a", "parent": "$s", "body": "A holds."}),
        // the reflects blocks' own section: in A's section each would be A's section neighbor
        // and owe a confirm too (nb8, D-YXBXH), so the ops would count 2n confirm items
        json!({"op": "create", "type": "section", "id": "$rs", "parent": "$d", "fields": {"title": "Module"}}),
    ];
    for i in 0..n {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("N{i} builds on {{{{$a}}}}.")}));
    }
    let w = write(&mut r, "pfix", json!(ops)).expect("write the plan claims");
    land(&mut r, "pfix").expect("land the plan claims");
    let (section, term, a, module) = (
        w.created["$s"].clone(),
        w.created["$t"].clone(),
        w.created["$a"].clone(),
        w.created["$rs"].clone(),
    );
    // the n accepted decisions that use the term
    for i in 0..n {
        r.decide(
            &writer(),
            "pdec",
            DecisionInput {
                parent: section.clone(),
                statement: format!("Plan perf decision {i}"),
                body: format!("Uses the {{{{{term}}}}}."),
                ..Default::default()
            },
        )
        .expect("decide");
    }
    land(&mut r, "pdec").expect("land the decisions");
    // the checkout: a commit that cites A, then the reflects blocks, then one matched-file change
    let g = crate::git_repo::GitRepo::new();
    g.write("src/m.rs", "one\n");
    g.commit(&format!("start\n\nImplements: {a}"));
    g.link(&copy);
    let ops: Vec<_> = (0..n)
        .map(|i| json!({"op": "create", "type": "claim", "parent": module, "body": format!("R{i} follows the module."), "fields": {"reflects": ["src/*.rs"]}}))
        .collect();
    write(&mut r, "prefl", json!(ops)).expect("write the reflects blocks");
    land(&mut r, "prefl").expect("land the reflects blocks");
    g.write("src/m.rs", "two\n");
    g.commit("change the module");

    let edit_a =
        |i: usize| json!([{"op": "update", "id": a, "body": format!("A holds, take {i}.")}]);
    let mut facts = PlanFacts::default();
    let mut found: BTreeMap<&'static str, Measure> = BTreeMap::new();

    // plan_read: one complete plan of a view that changes A
    plan_view(&mut r, "pread", edit_a(0));
    let q = PlanQuery {
        view: Some("pread".into()),
        max_tokens: Some(PLAN_MAX_TOKENS),
        ..Default::default()
    };
    r.read().change_plan(&q, "pread").expect("warm the read");
    found.insert(
        "plan_read",
        measure_timed(&format!("plan_read{sfx}"), read_runs, |_| {
            let s = Instant::now();
            let p = r.read().change_plan(&q, "pread").expect("the plan");
            let took = s.elapsed();
            assert_eq!(p.counts.by_kind["confirm"].open, n, "the confirm items");
            assert_eq!(p.counts.by_kind["update_implementation"].open, 1);
            assert!(!p.code.unavailable, "the checkout is linked");
            facts.items = p.counts.open + p.counts.closed + p.counts.deferred;
            facts.code_files = p.code.files;
            assert!(p.items.iter().all(|row| matches!(row, PlanRow::Live(_))));
            took
        }),
    );

    // plan_answer_300: one durable call that confirms every confirm item of a fresh view
    found.insert(
        "plan_answer_300",
        measure_timed(&format!("plan_answer_300{sfx}"), runs.write, |i| {
            let view = format!("pans{i}");
            plan_view(&mut r, &view, edit_a(i + 1));
            let items = open_confirm_items(&r, &view);
            assert_eq!(items.len(), n, "the confirm items of {view}");
            let answers = confirm_answers(&items);
            let s = Instant::now();
            r.answer_plan(&writer(), &view, &answers)
                .expect("answer the plan");
            let took = s.elapsed();
            facts.answers = answers.len();
            assert!(open_confirm_items(&r, &view).is_empty(), "all are answered");
            took
        }),
    );

    // reaffirm_300: one bulk write of re-affirmations for the decisions that use the term
    found.insert(
        "reaffirm_300",
        measure_timed(&format!("reaffirm_300{sfx}"), runs.write, |i| {
            let view = format!("praf{i}");
            plan_view(
                &mut r,
                &view,
                json!([{"op": "update", "id": term, "body": format!("Balances, take {i}.")}]),
            );
            let ops =
                json!([{"op": "reaffirm", "because": term, "reason": "The decision still holds."}]);
            let s = Instant::now();
            let res = write(&mut r, &view, ops).expect("re-affirm");
            let took = s.elapsed();
            assert_eq!(res.reaffirmed.len(), n, "the re-affirmed decisions");
            facts.members = res.reaffirmed.len();
            took
        }),
    );

    // reflects_suspects: before any landing moves canon's structural suspects
    r.read()
        .suspect_details(&Scope::Canon)
        .expect("warm the read");
    found.insert(
        "reflects_suspects",
        measure_timed(&format!("reflects_suspects{sfx}"), read_runs, |_| {
            let s = Instant::now();
            let rows = r.read().suspect_details(&Scope::Canon).expect("suspects");
            let took = s.elapsed();
            let code: Vec<_> = rows.iter().filter(|x| x.reason == "code_changed").collect();
            assert_eq!(code.len(), n, "the changed reflects blocks");
            facts.reflects = code.len();
            facts.matched_files = code
                .first()
                .map_or(0, |x| x.paths.as_ref().map_or(0, Vec::len));
            took
        }),
    );

    // plan_seal: one approved landing of a version with its answered, bound plan (no deferral)
    found.insert(
        "plan_seal",
        measure_timed(&format!("plan_seal{sfx}"), runs.write, |i| {
            let view = format!("pseal{i}");
            plan_view(&mut r, &view, edit_a(1000 + i));
            let items = open_confirm_items(&r, &view);
            assert_eq!(items.len(), n, "the confirm items of {view}");
            r.answer_plan(&writer(), &view, &confirm_answers(&items))
                .expect("answer the plan");
            let summary = crate::intake::summary_for(&r, &view);
            let p = r
                .propose(&writer(), &view, &view, summary)
                .expect("propose");
            crate::intake::confirm_before_landing(&mut r, &approver(), &p);
            let s = Instant::now();
            let landing = r.land(&approver(), &p.id).expect("land");
            let took = s.elapsed();
            if i == 0 {
                let q = PlanQuery {
                    landing: Some(landing),
                    max_tokens: Some(PLAN_MAX_TOKENS),
                    ..Default::default()
                };
                let sealed = r.read().change_plan(&q, &view).expect("the sealed plan");
                facts.sealed = sealed
                    .items
                    .iter()
                    .filter(|row| matches!(row, PlanRow::Sealed(_)))
                    .count();
                assert!(facts.sealed >= n, "the landing sealed its items");
            }
            took
        }),
    );

    eprintln!(
        "plan ops{sfx}: plan items {} (code files {}), answers {}, sealed items {}, \
         re-affirmed decisions {}, changed reflects blocks {} ({} matched file)",
        facts.items,
        facts.code_files,
        facts.answers,
        facts.sealed,
        facts.members,
        facts.reflects,
        facts.matched_files
    );
    drop(r);
    drop(g);
    std::fs::remove_dir_all(&copy).expect("remove the copy");
    for op in PLAN_OPS {
        out.push(found.remove(op).expect("every op ran"));
    }
    facts
}

/// [`publication_costs`] into `out`, with each op's output facts on standard error for the
/// ledger. `sfx` names the tier (`""` or `_50k`).
fn tier_publication_costs(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
) {
    let (measures, costs) = publication_costs(proj, parent, sfx, runs);
    for c in &costs {
        eprintln!(
            "{}: {} files, {} bytes, hash {}",
            c.op, c.files, c.bytes, c.hash
        );
    }
    out.extend(measures);
}

/// The profile ops of the live site (D-CWC91, D-DK03K; core tb-A4DAV), in the order
/// [`site_profiles`] measures them. All are reported with no ceiling.
const SITE_PROFILE_OPS: [&str; 5] = [
    "site_profile_build",
    "site_profile_review",
    "site_profile_menu",
    "site_profile_get_page",
    "site_profile_event_after_land",
];

/// The samples of `site_profile_get_page`, as `site_get_page` takes.
const SITE_PROFILE_GET_RUNS: usize = 50;

/// The key of the profile that selects the edited doc, and of the one that does not.
const PROFILE_IN: &str = "perf-prs-in";
const PROFILE_OUT: &str = "perf-prs-out";

/// The fixture facts of the profile ops, reported beside the timings (no timing is a fact).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileFacts {
    /// The docs the profile with the edited doc selects in canon.
    selected_docs: usize,
    /// The bytes of the files of that profile's cold canon build.
    rendered_bytes: u64,
    /// The blocks the proposal's profile review counts as changed (its chip), as the renderer
    /// worked them out from the selected old and new sides.
    review_blocks: usize,
}

/// A count callback of the versions page that keeps its answers in `cache`, as the live site's
/// cache keeps the full-source counts of views and proposals: a view by its head and base, any
/// other scope by its name.
fn cached_counts<'a>(
    st: &'a rdy_engine::ReadState,
    cache: &'a mut BTreeMap<String, usize>,
) -> impl FnMut(&Scope) -> Result<usize, rdy_engine::RdyError> + 'a {
    move |s| {
        let key = match s {
            Scope::View(n) => format!(
                "{s:?}|{:?}|{:?}",
                st.view_head(n).map(|h| h.head),
                st.effective_base(n)
            ),
            _ => format!("{s:?}"),
        };
        if let Some(n) = cache.get(&key) {
            return Ok(*n);
        }
        let n = rdy_render::menu::docs_changed(st, s)?;
        cache.insert(key, n);
        Ok(n)
    }
}

/// The review blocks a profile build counts, read from its rendered version label (the review
/// part of the colophon: `proposal: {title}, 4 changes, not landed`, `1 change`, or `no changes
/// yet`). The renderer worked the count out of the selected old and new sides
/// (`Review::changed_blocks`): it is the figure of the review chip.
fn rendered_review_blocks(label: &str) -> usize {
    let part = label.rsplit(" \u{b7} ").next().unwrap_or(label);
    let Some(counted) = part.strip_suffix(", not landed") else {
        return 0;
    };
    let n = counted.rsplit(", ").next().unwrap_or(counted);
    n.split(' ')
        .next()
        .and_then(|w| w.parse().ok())
        .unwrap_or_else(|| panic!("no change count in the label {label:?}"))
}

/// The profile ops (D-CWC91, D-DK03K), all reported with no ceiling. `proj` is closed. A copy of
/// it gets two public profiles in one landing: `perf-prs-in` selects the doc `fx` edits and the
/// first half of the others (in sorted id order, rounded up and capped at
/// [`PUBLICATION_SELECT_CAP`]), `perf-prs-out` the same count of the others. A view then changes
/// the doc's body and the first profile's selection (one doc out, one in) and is proposed. The
/// profiles, the proposal, the open handle, the warmed states, the daemon, the profile-only
/// listener, its first build and its page stream are made outside every timer. The copy is
/// removed before this returns.
///
/// - `site_profile_build`: `build_profile_live` of the profile in canon, with a fresh
///   `ProfileHistoryMemo` each run: resolution, the reference check, the pages, the history chip.
/// - `site_profile_review`: the same in the proposal, a fresh memo each run: both selected sides
///   and their comparison.
/// - `site_profile_menu`: `build_versions_for` the proposal and the profile, with the profile
///   rows and the source counts of proposals and views filled in by one build beforehand.
/// - `site_profile_get_page`: `GET` of the edited doc's page on the profile-only listener.
/// - `site_profile_event_after_land`: a landed body edit of that doc through the writer, from the
///   return of that landing (the writer has replied) to the `Reload` of the page's stream.
fn site_profiles(
    proj: &std::path::Path,
    parent: &std::path::Path,
    fx: &Fixture,
    sfx: &str,
    build_runs: usize,
    runs: &Runs,
) -> (Vec<Measure>, ProfileFacts) {
    use rdy_engine::diff::diff_states;
    use rdy_engine::publication::resolve_inspection;
    use rdy_engine::site_scope::proposal_ref;
    use rdy_render::live::{ProfileHistoryMemo, build_profile_live};
    use rdy_render::menu::build_versions_for;
    let copy = parent.join(format!("p-prof{sfx}"));
    copy_project(proj, &copy);
    let mut r = Rdy::open(&copy).expect("open the copy");
    let edited = r
        .read()
        .resolve_path(&Scope::Canon, &fx.doc_path)
        .expect("the fixture doc")
        .to_string();
    let m = r.read().materialized(&Scope::Canon).expect("canon");
    let mut others: Vec<String> = m
        .iter()
        .filter(|b| b.block_type == rdy_model::tree::DOC && b.id.to_string() != edited)
        .map(|b| b.id.to_string())
        .collect();
    others.sort();
    drop(m);
    let take = (others.len() + 1)
        .div_ceil(2)
        .min(PUBLICATION_SELECT_CAP)
        .min(others.len());
    let mut inside = vec![edited.clone()];
    inside.extend(others[..take - 1].iter().cloned());
    let outside: Vec<String> = others[..take].to_vec();
    let made = write(
        &mut r,
        "prfa",
        json!([
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "prs-admin", "title": "Profile admin", "doc_type": "page"}},
            {"op": "create", "type": "publication_profile", "id": "$in", "parent": "$admin",
             "fields": {"key": PROFILE_IN, "title": "Perf with the edit", "audience": "public", "select": inside}},
            {"op": "create", "type": "publication_profile", "id": "$out", "parent": "$admin",
             "fields": {"key": PROFILE_OUT, "title": "Perf without the edit", "audience": "public", "select": outside}}
        ]),
    )
    .expect("write the profiles");
    land(&mut r, "prfa").expect("land the profiles");
    // the proposal: the doc's body changes, and one selected doc leaves the profile for another
    let mut changed = inside.clone();
    if changed.len() > 1 {
        changed.pop();
    }
    changed.push(others[take - 1].clone());
    write(
        &mut r,
        "prfr",
        json!([
            {"op": "update", "id": fx.claim.to_string(), "body": "Reviewed in the profile."},
            {"op": "create", "type": "decision", "parent": fx.section.to_string(),
             "fields": {"statement": "The profile review is audited", "status": "proposed"}},
            {"op": "update", "id": made.created["$in"], "fields": {"select": changed}}
        ]),
    )
    .expect("write the proposal's changes");
    let proposal = r
        .propose(&writer(), "prfr", "Profile review", None)
        .expect("propose");
    let pref = proposal_ref(&proposal.r#ref).expect("the proposal's ref");

    let st = r.read();
    let pscope = st
        .resolve_scope(&format!("proposal:{}", proposal.r#ref))
        .expect("the proposal's scope");
    st.materialized(&Scope::Canon).expect("warm canon");
    st.materialized(&pscope).expect("warm the proposal");
    let canon_target = |key: &str| SiteTarget::Profile {
        scope: ScopeRef::Canon,
        key: key.into(),
    };
    let proposal_target = SiteTarget::Profile {
        scope: ScopeRef::Proposal(pref.clone()),
        key: PROFILE_IN.into(),
    };
    let page = format!("{}.html", fx.doc_path);

    // the facts, and the two profiles' difference in the edited doc's page
    let selected = resolve_inspection(&st, &Scope::Canon, PROFILE_IN).expect("the profile");
    let without = resolve_inspection(&st, &Scope::Canon, PROFILE_OUT).expect("the other profile");
    assert_eq!(selected.docs.len(), take, "the profile selects its docs");
    assert_eq!(
        without.docs.len(),
        take,
        "the other profile selects its docs"
    );
    let mut memo = ProfileHistoryMemo::default();
    let first = build_profile_live(&st, &canon_target(PROFILE_IN), &mut memo).expect("build");
    assert!(first.live.files.contains_key(&page), "no page {page}");
    let other = build_profile_live(&st, &canon_target(PROFILE_OUT), &mut memo).expect("build");
    assert!(
        !other.live.files.contains_key(&page),
        "the other profile has the edited page"
    );
    let rendered_bytes: u64 = first.live.files.values().map(|b| b.len() as u64).sum();
    // the review count is the renderer's own, from the label of the cold review build; the raw
    // entries of the block diff also hold the proposal's decision, which no reader sees, so the
    // two differ in this fixture
    let reviewed = resolve_inspection(&st, &pscope, PROFILE_IN).expect("the proposal's profile");
    let raw_entries = diff_states(&selected.m, &reviewed.m).entries.len();
    let review = build_profile_live(&st, &proposal_target, &mut memo).expect("build the review");
    let review_blocks = rendered_review_blocks(&review.live.label);
    assert!(
        review.live.header.contains(&format!("+{review_blocks}")),
        "the header chip and the label disagree: {}",
        review.live.header
    );
    assert!(
        review_blocks > 0 && review_blocks < raw_entries,
        "the review counts {review_blocks} of {raw_entries} changed blocks"
    );
    drop(review);
    let facts = ProfileFacts {
        selected_docs: selected.docs.len(),
        rendered_bytes,
        review_blocks,
    };
    drop((selected, without, reviewed, first, other));

    let mut out = vec![];
    let name = |i: usize| format!("{}{sfx}", SITE_PROFILE_OPS[i]);
    out.push(measure(&name(0), build_runs, |_| {
        let mut memo = ProfileHistoryMemo::default();
        let b = build_profile_live(&st, &canon_target(PROFILE_IN), &mut memo).expect("build");
        std::hint::black_box(b);
    }));
    out.push(measure(&name(1), build_runs, |_| {
        let mut memo = ProfileHistoryMemo::default();
        let b = build_profile_live(&st, &proposal_target, &mut memo).expect("build the review");
        std::hint::black_box(b);
    }));
    let menu = SiteTarget::Menu {
        scope: ScopeRef::Proposal(pref),
        profile: Some(PROFILE_IN.into()),
    };
    let mut cache: BTreeMap<String, usize> = BTreeMap::new();
    let filled =
        build_versions_for(&st, &menu, &mut cached_counts(&st, &mut cache)).expect("the menu");
    let menu_page = String::from_utf8_lossy(&filled.files["index.html"]).into_owned();
    for title in ["Perf with the edit", "Perf without the edit"] {
        assert!(menu_page.contains(title), "the menu lists {title}");
    }
    out.push(measure(&name(2), build_runs, |_| {
        let st = r.read();
        let b =
            build_versions_for(&st, &menu, &mut cached_counts(&st, &mut cache)).expect("the menu");
        std::hint::black_box(b);
    }));
    drop(filled);
    drop(st);
    drop(r);

    // the live ops, on a daemon over the copy
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime");
    let (run, hold) = site_daemon_start(&copy, Duration::from_secs(60));
    drop(rt.block_on(daemon_ready(&copy)));
    let sh = std::sync::Arc::clone(run.shared());
    let info = rdy_daemon::site::ensure_profile_site(std::sync::Arc::clone(&sh), PROFILE_IN)
        .expect("the profile's listener");
    let base = info.url.expect("the listener's address");
    let only = SiteTarget::ProfileOnly {
        key: PROFILE_IN.into(),
    };
    let b = sh.site.refresh(&sh, &only).expect("the profile builds");
    assert!(b.live.revs.contains_key(&page), "no page {page} live");
    let url = format!("{base}{page}");
    // one untimed request, so the timed ones read a warm build
    assert_eq!(
        crate::http::get(&url).status,
        200,
        "GET {url} (transport: {})",
        crate::http::last_transport()
    );
    out.push(measure(&name(3), SITE_PROFILE_GET_RUNS, |_| {
        let got = crate::http::get(&url);
        assert_eq!(got.status, 200, "GET {url} (transport: {})", got.transport);
    }));

    let claim = fx.claim.to_string();
    let mut sub = sh
        .site
        .subscribe(&sh, &only, &page, &b.live.revs[&page], &b.live.label_rev)
        .unwrap_or_else(|_| panic!("the site is busy"));
    out.push(measure_timed(&name(4), runs.write, |i| {
        drain_events(&mut sub);
        // the writer has sealed, built, published and replied when the landing returns: the
        // sample starts there and ends at the stream's event
        edit_claim_on_writer(
            &sh,
            &claim,
            &format!("spe-{i}"),
            format!("Landed {i}."),
            true,
        );
        let s = Instant::now();
        await_reload(&rt, &mut sub);
        let took = s.elapsed();
        // let the worker finish what the run's publishes started, outside the timer
        sh.site.refresh(&sh, &only).expect("the profile builds");
        took
    }));
    drop(sub);
    drop(rt);
    drop(hold);
    daemon_stop(run);
    std::fs::remove_dir_all(&copy).expect("remove the copy");
    (out, facts)
}

/// [`site_profiles`] into `out`, with the three fixture facts on standard error for the ledger.
/// `sfx` names the tier (`""` or `_50k`).
fn tier_site_profiles(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    fx: &Fixture,
    sfx: &str,
    build_runs: usize,
    runs: &Runs,
) {
    let (measures, facts) = site_profiles(proj, parent, fx, sfx, build_runs, runs);
    eprintln!(
        "site_profile{sfx}: {} selected docs, {} rendered bytes, {} selected review blocks",
        facts.selected_docs, facts.rendered_bytes, facts.review_blocks
    );
    out.extend(measures);
}

/// The runs of each signature op, in both tiers: the ops are pure reads of a few microseconds.
const SIGNATURE_RUNS: usize = 200;

/// `signature_check`, `signature_check_sk` and `signature_lookup`: the cost of the offline check
/// of one stored signature, and of reading the signatures of one subject
/// (D-1Z951, D-17AA8). Reported only: no ceiling, no baseline (D-PACK3).
///
/// The two checks run `check_signature` over a fixed public vector each, a plain Ed25519 key and
/// a simulated security key whose flags report user presence ([`crate::signing::vector`]). The
/// context and the parsed trust input are made outside the loop, and no agent, authenticator or
/// touch is involved: the pure check is all that is measured. The lookup reads 100 signatures of
/// one landing, the record and its derived-table row each, from a copy of the closed project
/// `proj` made under `parent` and removed again, so the project never grows.
fn tier_signatures(
    out: &mut Vec<Measure>,
    proj: &std::path::Path,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
) {
    use rdy_engine::signature_check::check_signature;
    use std::hint::black_box;
    for (name, sk) in [("signature_check", false), ("signature_check_sk", true)] {
        let v = crate::signing::vector(sk);
        out.push(measure(&format!("{name}{sfx}"), runs, |_| {
            let c = check_signature(black_box(&v.record), &v.context, Some(&v.trust));
            assert!(c.code.is_none(), "the fixed vector is valid: {c:?}");
            black_box(c);
        }));
    }
    let work = parent.join(format!("sg{sfx}"));
    copy_project(proj, &work);
    let mut r = Rdy::open(&work).expect("open the copy");
    let (subject, landing) = r
        .read()
        .landings()
        .expect("landings")
        .into_iter()
        .find(|(_, l)| l.assurance == rdy_model::Assurance::Local)
        .expect("a landing the person approved");
    let repo = r.read().repo_id().expect("repo id");
    let one = crate::signing::sign_record(
        subject,
        rdy_model::signature::StatementSource::Approval(&landing),
        repo,
        rdy_model::Provenance {
            actor: "human:perf".into(),
            run: None,
            role: Role::Approver,
            at_ms: 0,
        },
        crate::signing::TestKey::Person,
    );
    // 100 records of one subject, told apart by who asked and when (not covered by the SSHSIG)
    let many: Vec<_> = (0..100)
        .map(|i| {
            let mut g = one.clone();
            g.signed_by.at_ms = i;
            g
        })
        .collect();
    let frames = rdy_store::signature::frames(&many).expect("frames");
    r.store_mut().write(frames).expect("write the signatures");
    r.seal_open().expect("seal");
    {
        let st = r.read();
        let reader = st.reader();
        out.push(measure(&format!("signature_lookup{sfx}"), runs, |_| {
            let ids = reader.signatures_of(&subject).expect("lookup");
            assert_eq!(ids.len(), 100);
            for id in &ids {
                black_box(reader.signature(id).expect("decode"));
            }
        }));
    }
    drop(r);
    std::fs::remove_dir_all(&work).expect("remove the copy");
}

/// The nine operations Task 15 reports (D-TX3KH, D-EHC2C, D-WWAK7; tb-A4DAV). The replay sizes
/// count source changes; the others count blocks. The 10,000-block operations also run in the
/// large tier, under the `_50k` names.
pub const M3A_OPS: [&str; 9] = [
    "m3a_replay_1",
    "m3a_replay_100",
    "m3a_replay_1000",
    "m3a_landing_ties_1000",
    "m3a_landing_ties_10000",
    "m3a_read_only_reindex_1000",
    "m3a_read_only_reindex_10000",
    "m3a_upgrade_backup_1000",
    "m3a_upgrade_backup_10000",
];

/// The sizes one run of [`tier_m3a`] measures: replay source changes, and the blocks of the
/// landing, read-only and upgrade fixtures.
struct M3aSizes {
    replay: &'static [usize],
    blocks: &'static [usize],
}

/// The typical tier: all nine operations.
const M3A_TYPICAL: M3aSizes = M3aSizes {
    replay: &[1, 100, 1000],
    blocks: &[1000, 10_000],
};

/// The large tier: the 10,000-block operations, under the `_50k` names. No new machine class.
const M3A_LARGE: M3aSizes = M3aSizes {
    replay: &[],
    blocks: &[10_000],
};

/// Claims one fixture write creates or edits (a write holds at most this many ops).
const M3A_BATCH: usize = 500;
/// The view whose changes the replay fixtures replay, and the view they replay into.
const M3A_SOURCE_VIEW: &str = "m3a-src";
const M3A_TARGET_VIEW: &str = "m3a-tgt";
/// The two views that append one claim each under the landing fixture's parent.
const M3A_VIEW_A: &str = "m3a-a";
const M3A_VIEW_B: &str = "m3a-b";
/// The step id of the injected upgrade registry: one metadata step.
const M3A_STEP: &str = "add_test";

/// What one M3a operation printed beside its timing, for the first run of each: the fixture's
/// blocks, the source changes and ops the operation worked on, the log bytes and the frames
/// (retained objects) the project holds once the operation is done, and the operation's own
/// checks. No timing is a fact, and no test compares one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct M3aFacts {
    op: String,
    blocks: usize,
    sources: usize,
    ops: usize,
    bytes: u64,
    objects: u64,
    extra: Vec<(&'static str, u64)>,
}

impl M3aFacts {
    #[cfg(test)]
    fn extra(&self, key: &str) -> u64 {
        self.extra
            .iter()
            .find(|(k, _)| *k == key)
            .unwrap_or_else(|| panic!("{}: no fact {key}", self.op))
            .1
    }

    fn print(&self) {
        let extra: String = self
            .extra
            .iter()
            .map(|(k, v)| format!(", {k} {v}"))
            .collect();
        eprintln!(
            "{}: blocks {}, sources {}, ops {}, bytes {}, retained objects {}{extra}",
            self.op, self.blocks, self.sources, self.ops, self.bytes, self.objects
        );
    }
}

/// A landed canon of one doc, one section and `claims.len()` claims under it, closed.
struct M3aBase {
    dir: std::path::PathBuf,
    section: BlockId,
    claims: Vec<BlockId>,
}

/// Builds the canon of `n` claims under `parent` and closes it. Outside every timer.
fn m3a_base(parent: &std::path::Path, sfx: &str, n: usize) -> M3aBase {
    let dir = parent.join(format!("m3a{sfx}-base-{n}"));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut r = Rdy::init(&dir, "rdy-standard").expect("init");
    let w = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "m3a", "title": "M3a", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    )
    .expect("seed write");
    let section = BlockId::parse(&w.created["$s"]).expect("section id");
    let mut claims = Vec::with_capacity(n);
    for first in (0..n).step_by(M3A_BATCH) {
        let last = (first + M3A_BATCH).min(n);
        let ops: Vec<serde_json::Value> = (first..last)
            .map(|i| json!({"op": "create", "type": "claim", "parent": section.to_string(), "body": format!("Claim {i}.")}))
            .collect();
        let w = write(&mut r, "seed", serde_json::Value::Array(ops)).expect("claims write");
        for k in 0..last - first {
            claims.push(BlockId::parse(&w.created[&format!("op{k}")]).expect("claim id"));
        }
    }
    land(&mut r, "seed").expect("land the canon");
    r.close().expect("close");
    M3aBase {
        dir,
        section,
        claims,
    }
}

/// The bytes of every file under `dir`.
fn dir_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| {
            let e = e.expect("entry");
            let m = std::fs::symlink_metadata(e.path()).expect("metadata");
            if m.is_dir() {
                dir_bytes(&e.path())
            } else {
                m.len()
            }
        })
        .sum()
}

/// Every file under `dir` with its length and content hash, in path order.
fn dir_digest(dir: &std::path::Path) -> Vec<(std::path::PathBuf, u64, Hash)> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).expect("read_dir") {
        let p = e.expect("entry").path();
        if std::fs::symlink_metadata(&p).expect("metadata").is_dir() {
            out.extend(dir_digest(&p));
        } else {
            let bytes = crate::platform::read_live_file(&p).expect("read");
            out.push((p, bytes.len() as u64, Hash::of(&bytes)));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// `m3a_replay_<n>`: replays `n` source changes, each one update of its own claim, into a view of
/// the same canon. Half the sources (every odd one) have a diverged target: the target view
/// holds another body for their claim, so each of those replays records a conflict. The
/// fixture's writes and every sample's copy stay outside the timer; `view_replay` alone is timed.
fn m3a_replay(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
    base: &M3aBase,
) -> M3aFacts {
    let n = base.claims.len();
    let op = format!("m3a_replay_{n}{sfx}");
    let fx = parent.join(format!("m3a{sfx}-replay-{n}"));
    copy_project(&base.dir, &fx);
    let (sources, diverged) = {
        let mut r = Rdy::open(&fx).expect("open the replay fixture");
        r.view_create(&writer(), M3A_TARGET_VIEW, None, false)
            .expect("create the target view");
        let mut sources = Vec::with_capacity(n);
        for (i, claim) in base.claims.iter().enumerate() {
            let w = write(
                &mut r,
                M3A_SOURCE_VIEW,
                json!([{"op": "update", "id": claim.to_string(), "body": format!("Replayed {i}.")}]),
            )
            .expect("source write");
            sources.push(w.change);
        }
        let odd: Vec<(usize, &BlockId)> = base
            .claims
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .collect();
        for chunk in odd.chunks(M3A_BATCH) {
            let ops: Vec<serde_json::Value> = chunk
                .iter()
                .map(|(i, c)| json!({"op": "update", "id": c.to_string(), "body": format!("Diverged {i}.")}))
                .collect();
            write(&mut r, M3A_TARGET_VIEW, serde_json::Value::Array(ops)).expect("target write");
        }
        r.close().expect("close the fixture");
        (sources, odd.len())
    };
    let want: BTreeSet<Hash> = sources
        .iter()
        .map(|s| s.parse().expect("change hash"))
        .collect();
    let mut facts = None;
    out.push(measure_timed(&op, runs, |i| {
        let work = parent.join(format!("m3a{sfx}-replay-{n}-run{i}"));
        copy_project(&fx, &work);
        let mut r = Rdy::open(&work).expect("open the copy");
        r.reconcile_transitions().expect("reconcile");
        let s = Instant::now();
        let res = r
            .view_replay(&writer(), M3A_TARGET_VIEW, &sources)
            .expect("replay");
        let took = s.elapsed();
        let mapped: BTreeSet<Hash> = res
            .replayed
            .iter()
            .map(|m| m.source.parse().expect("source hash"))
            .collect();
        let made: BTreeSet<Hash> = res
            .replayed
            .iter()
            .map(|m| m.change.parse().expect("replayed hash"))
            .collect();
        assert_eq!(res.replayed.len(), n, "one mapping row per source");
        assert_eq!(mapped, want, "every source is replayed once");
        assert_eq!(made.len(), n, "each source has its own new change");
        assert!(made.is_disjoint(&want), "a replay writes new changes");
        assert_eq!(
            res.conflicts.len(),
            diverged,
            "the diverged targets conflict"
        );
        if i == 0 {
            let objects = scan_frame_count(&r);
            drop(r);
            facts = Some(M3aFacts {
                op: op.clone(),
                blocks: n,
                sources: n,
                ops: n,
                bytes: segment_bytes(&work),
                objects,
                extra: vec![
                    ("mapped", mapped.len() as u64),
                    ("conflicts", res.conflicts.len() as u64),
                ],
            });
        } else {
            drop(r);
        }
        std::fs::remove_dir_all(&work).expect("remove the copy");
        took
    }));
    std::fs::remove_dir_all(&fx).expect("remove the fixture");
    let facts = facts.expect("one run");
    facts.print();
    facts
}

/// `m3a_landing_ties_<n>`: lands the second of two views that each appended one claim under a
/// section of `n` claims from the same canon. The first view is landed and the second is
/// proposed (with its exceptions confirmed) in the fixture; the second landing, which re-keys
/// its own block, is the only timed call. Both blocks hold distinct order keys afterwards.
fn m3a_landing(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
    base: &M3aBase,
) -> M3aFacts {
    let n = base.claims.len();
    let op = format!("m3a_landing_ties_{n}{sfx}");
    let fx = parent.join(format!("m3a{sfx}-landing-{n}"));
    copy_project(&base.dir, &fx);
    let section = base.section.to_string();
    let (proposal, a, b, changes, first) = {
        let mut r = Rdy::open(&fx).expect("open the landing fixture");
        let mut ids = vec![];
        for (view, body) in [
            (M3A_VIEW_A, "Appended by A."),
            (M3A_VIEW_B, "Appended by B."),
        ] {
            let w = write(
                &mut r,
                view,
                json!([{"op": "create", "type": "claim", "parent": section, "body": body}]),
            )
            .expect("append write");
            ids.push(BlockId::parse(&w.created["op0"]).expect("claim id"));
        }
        land(&mut r, M3A_VIEW_A).expect("land the first view");
        let first = r
            .read()
            .block(&Scope::Canon, &ids[0])
            .expect("the first claim")
            .order;
        let second = r
            .read()
            .block(&Scope::View(M3A_VIEW_B.into()), &ids[1])
            .expect("the second claim")
            .order;
        assert_eq!(
            first, second,
            "the two appended blocks tie before the landing"
        );
        let p = r
            .propose(
                &writer(),
                M3A_VIEW_B,
                M3A_VIEW_B,
                Some(crate::intake::TEST_SUMMARY),
            )
            .expect("propose the second view");
        crate::intake::confirm_before_landing(&mut r, &approver(), &p);
        r.close().expect("close the fixture");
        (
            p.id.clone(),
            ids[0].clone(),
            ids[1].clone(),
            p.changes,
            first,
        )
    };
    let mut facts = None;
    out.push(measure_timed(&op, runs, |i| {
        let work = parent.join(format!("m3a{sfx}-landing-{n}-run{i}"));
        copy_project(&fx, &work);
        let mut r = Rdy::open(&work).expect("open the copy");
        r.reconcile_transitions().expect("reconcile");
        let s = Instant::now();
        r.land(&approver(), &proposal)
            .expect("land the second view");
        let took = s.elapsed();
        let key = |id: &BlockId| {
            r.read()
                .block(&Scope::Canon, id)
                .expect("canon claim")
                .order
        };
        let (ka, kb) = (key(&a), key(&b));
        assert_eq!(ka, first, "the block landed first keeps its key");
        assert_ne!(ka, kb, "the landing gave its own block a key of its own");
        let distinct = BTreeSet::from([ka.clone(), kb.clone()]).len() as u64;
        if i == 0 {
            let objects = scan_frame_count(&r);
            drop(r);
            facts = Some(M3aFacts {
                op: op.clone(),
                blocks: n,
                sources: changes,
                ops: 1,
                bytes: segment_bytes(&work),
                objects,
                extra: vec![("distinct_keys", distinct)],
            });
        } else {
            drop(r);
        }
        std::fs::remove_dir_all(&work).expect("remove the copy");
        took
    }));
    std::fs::remove_dir_all(&fx).expect("remove the fixture");
    let facts = facts.expect("one run");
    facts.print();
    facts
}

/// `m3a_read_only_reindex_<n>`: the open of a read-only store of `n` claims whose derived index
/// is missing, so the open reads the sealed log into a private index. The fixture keeps its
/// regular lock file and one test read-only feature (activated by a blob, then unknown to this
/// rdy). Only `Rdy::open` is timed; the store's files are checked unchanged afterwards.
fn m3a_read_only(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
    base: &M3aBase,
) -> M3aFacts {
    let n = base.claims.len();
    let op = format!("m3a_read_only_reindex_{n}{sfx}");
    let fx = parent.join(format!("m3a{sfx}-readonly-{n}"));
    copy_project(&base.dir, &fx);
    {
        let _known = rdy_engine::read_only_feature_for_tests();
        let mut r = Rdy::open(&fx).expect("open the read-only fixture");
        r.store_mut()
            .put_blob(b"uses the read-only feature")
            .expect("blob");
        r.seal_open().expect("seal");
        assert!(
            r.store().features().has(rdy_store::format::TEST_FEATURE),
            "the log uses the test feature"
        );
        r.close().expect("close the fixture");
    }
    let store = fx.join(".rdy").join("store");
    std::fs::remove_file(store.join("index.redb")).expect("omit the derived index");
    assert!(
        std::fs::symlink_metadata(store.join("lock"))
            .expect("the lock file stays")
            .is_file(),
        "the lock file is a regular file"
    );
    let mut facts = None;
    out.push(measure_timed(&op, runs, |i| {
        let work = parent.join(format!("m3a{sfx}-readonly-{n}-run{i}"));
        copy_project(&fx, &work);
        let dir = work.join(".rdy").join("store");
        let before = dir_digest(&dir);
        let s = Instant::now();
        let r = Rdy::open(&work).expect("read-only open");
        let took = s.elapsed();
        assert!(
            r.is_read_only(),
            "the unknown feature makes the open read-only"
        );
        let unchanged = before == dir_digest(&dir);
        assert!(unchanged, "the source store is unchanged");
        if i == 0 {
            let objects = scan_frame_count(&r);
            facts = Some(M3aFacts {
                op: op.clone(),
                blocks: n,
                sources: 0,
                ops: 0,
                bytes: segment_bytes(&work),
                objects,
                extra: vec![("source_bytes_unchanged", u64::from(unchanged))],
            });
        }
        drop(r);
        std::fs::remove_dir_all(&work).expect("remove the copy");
        took
    }));
    std::fs::remove_dir_all(&fx).expect("remove the fixture");
    let facts = facts.expect("one run");
    facts.print();
    facts
}

/// The registry of the upgrade fixtures: one metadata step that adds the injected test feature.
fn m3a_registry() -> Vec<rdy_store::upgrade::UpgradeStep> {
    use rdy_store::format::{
        FeatureClass, StoreFeature, StoreFeatures, TEST_FEATURE, TEST_FEATURE_RDY,
    };
    vec![rdy_store::upgrade::UpgradeStep {
        id: M3A_STEP.into(),
        from: StoreFeatures::of(vec![]),
        to: StoreFeatures::of(vec![StoreFeature {
            name: TEST_FEATURE.into(),
            class: FeatureClass::Incompatible,
            required_rdy: TEST_FEATURE_RDY.into(),
        }]),
        action: rdy_store::upgrade::StepAction::Manifest,
        required: true,
    }]
}

/// `m3a_upgrade_backup_<n>`: the store upgrade of a project of `n` claims through the engine's
/// maintenance with the injected registry: one metadata step, the backup, the reindex, the full
/// `Rdy::fsck` and the `FORMAT` mirror. The nonempty transaction is what is timed.
fn m3a_upgrade(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
    base: &M3aBase,
) -> M3aFacts {
    use rdy_store::format::{FeatureClass, TEST_FEATURE, inject_test_feature};
    let n = base.claims.len();
    let op = format!("m3a_upgrade_backup_{n}{sfx}");
    let fx = parent.join(format!("m3a{sfx}-upgrade-{n}"));
    copy_project(&base.dir, &fx);
    let registry = m3a_registry();
    let _known = inject_test_feature(FeatureClass::Incompatible, rdy_store::kinds::INTENT);
    let mut facts = None;
    out.push(measure_timed(&op, runs, |i| {
        let work = parent.join(format!("m3a{sfx}-upgrade-{n}-run{i}"));
        copy_project(&fx, &work);
        let s = Instant::now();
        let report = rdy_engine::maintenance::run_with_registry_for_tests(&work, false, &registry)
            .expect("upgrade");
        let took = s.elapsed();
        assert!(
            report.changed && report.reindexed && report.checked,
            "{report:?}"
        );
        assert_eq!(report.steps, [M3A_STEP.to_string()]);
        assert!(report.batch.is_some(), "one upgrade batch");
        let backup = report.backup.clone().expect("a backup");
        assert!(backup.is_dir(), "the backup stays beside the store");
        let receipt = report.receipt.as_ref().expect("one upgrade receipt");
        assert_eq!(receipt.steps, [M3A_STEP.to_string()]);
        let receipts = u64::from(report.receipt.is_some());
        let mirror = rdy_store::format::read_format_file(&work.join(".rdy").join("store"))
            .expect("read FORMAT")
            .expect("FORMAT is published");
        assert!(
            mirror.has(TEST_FEATURE),
            "the mirror holds the new manifest"
        );
        if i == 0 {
            let r = Rdy::open(&work).expect("open the upgraded copy");
            let objects = scan_frame_count(&r);
            drop(r);
            facts = Some(M3aFacts {
                op: op.clone(),
                blocks: n,
                sources: report.steps.len(),
                ops: 0,
                bytes: segment_bytes(&work),
                objects,
                extra: vec![("receipts", receipts), ("backup_bytes", dir_bytes(&backup))],
            });
        }
        std::fs::remove_dir_all(&work).expect("remove the copy");
        took
    }));
    std::fs::remove_dir_all(&fx).expect("remove the fixture");
    let facts = facts.expect("one run");
    facts.print();
    facts
}

/// The M3a operations (Task 15): replay, the landing's order-key re-key, the read-only reindex
/// and the store upgrade, each on projects of their own under `parent` (they move nothing the
/// other tiers measure). Replay runs at `sizes.replay` source changes and the others at
/// `sizes.blocks` blocks; `sfx` names the tier (`""` or `_50k`). Reported only: no ceiling.
fn tier_m3a(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    runs: usize,
    sizes: &M3aSizes,
) -> Vec<M3aFacts> {
    let mut bases: BTreeMap<usize, M3aBase> = BTreeMap::new();
    for &n in sizes.replay.iter().chain(sizes.blocks) {
        bases.entry(n).or_insert_with(|| m3a_base(parent, sfx, n));
    }
    let mut facts = vec![];
    for n in sizes.replay {
        facts.push(m3a_replay(out, parent, sfx, runs, &bases[n]));
    }
    for n in sizes.blocks {
        facts.push(m3a_landing(out, parent, sfx, runs, &bases[n]));
    }
    for n in sizes.blocks {
        facts.push(m3a_read_only(out, parent, sfx, runs, &bases[n]));
    }
    for n in sizes.blocks {
        facts.push(m3a_upgrade(out, parent, sfx, runs, &bases[n]));
    }
    for base in bases.values() {
        std::fs::remove_dir_all(&base.dir).expect("remove the base");
    }
    facts
}

/// `diff_since`: the block and word diff from the tier's tag to canon, as the page of the changes
/// since the tag reads it (`render` builds it among its pages). The tag's landing is found outside
/// the timer. Only the 10k tier is tagged (F3).
fn tier_diff_since(out: &mut Vec<Measure>, r: &Rdy, tag: &str, runs: usize) {
    let from = r
        .read()
        .resolve_scope(&format!("tag:{tag}"))
        .expect("the tag's scope");
    out.push(measure("diff_since", runs, |_| {
        let d = r.read().diff(&from, &Scope::Canon).expect("diff");
        std::hint::black_box(d);
    }));
}

/// `site_versions_page` and `site_versions_page_warm`: the live versions page with every open view
/// and proposal counted. Cold has no cache. Warm keeps the counts by what each reads (the scope,
/// its head and its base, as the site's cache does), fills them with one build outside the timer,
/// and times each build after one commit into `view`, so one view is recounted. Run after the
/// view ops, so the tier's open views are all counted.
fn tier_versions_page(out: &mut Vec<Measure>, r: &mut Rdy, view: &str, runs: usize) {
    out.push(measure("site_versions_page", runs, |_| {
        let st = r.read();
        let b =
            rdy_render::menu::build_versions(&st, &mut |s| rdy_render::menu::docs_changed(&st, s))
                .expect("versions page");
        std::hint::black_box(b);
    }));
    let mut cache: BTreeMap<String, usize> = BTreeMap::new();
    let build = |r: &Rdy, cache: &mut BTreeMap<String, usize>| {
        let st = r.read();
        let b = rdy_render::menu::build_versions(&st, &mut |s| {
            let key = match s {
                Scope::View(n) => format!(
                    "{s:?}|{:?}|{:?}",
                    st.view_head(n).map(|h| h.head),
                    st.effective_base(n)
                ),
                _ => format!("{s:?}"),
            };
            if let Some(n) = cache.get(&key) {
                return Ok(*n);
            }
            let n = rdy_render::menu::docs_changed(&st, s)?;
            cache.insert(key, n);
            Ok(n)
        })
        .expect("versions page");
        std::hint::black_box(b);
    };
    build(r, &mut cache);
    out.push(measure_timed("site_versions_page_warm", runs, |i| {
        doc_write(r, view, &format!("vp-{i}"));
        let s = Instant::now();
        build(r, &mut cache);
        s.elapsed()
    }));
}

/// `site_build_live`: the live site's full build of canon, from one state (compare with
/// `render`, which writes the same pages to disk).
fn tier_site_build(out: &mut Vec<Measure>, r: &Rdy, sfx: &str, runs: usize) {
    out.push(measure(&format!("site_build_live{sfx}"), runs, |_| {
        let canon = SiteTarget::Source(ScopeRef::Canon);
        rdy_render::live::build_live(&r.read(), &Scope::Canon, &canon).expect("build_live");
    }));
}

/// `render_dense` and `site_build_live_dense`: the render and the live build of the dense
/// fixture ([`testkit::generate_dense`]), where many accepted decisions reach each block through
/// the entities it describes, on a project of its own under `parent`. `scale` multiplies the
/// docs and the entities, so the blocks and links grow and each block's fan-out stays. Both ops
/// are compared against the class baseline ([`TargetClass::Target`]).
fn tier_render_dense(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    sfx: &str,
    scale: usize,
    runs: usize,
) {
    let proj = parent.join(format!("p-dense{sfx}"));
    std::fs::create_dir_all(&proj).expect("mkdir");
    testkit::generate_dense(
        &proj,
        scale * testkit::DENSE_DOCS,
        testkit::DENSE_BLOCKS_PER_DOC,
        scale * testkit::DENSE_ENTITIES,
        testkit::DENSE_DECISIONS_PER_ENTITY,
    );
    let r = Rdy::open(&proj).expect("open");
    let sfx = format!("_dense{sfx}");
    tier_render(out, &r, parent, &sfx, runs);
    tier_site_build(out, &r, &sfx, runs);
}

/// Waits for the `Reload` of an open page's stream (any `Label` before it is skipped). A stream
/// that ends, or a `Reload` that does not come in a minute, fails the op.
fn await_reload(rt: &tokio::runtime::Runtime, sub: &mut Subscription) {
    let got = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                match sub.rx.recv().await {
                    Some(LiveEvent::Reload) => return,
                    Some(LiveEvent::Label { .. }) => {}
                    None => panic!("the page's stream ended before its Reload"),
                }
            }
        })
        .await
    });
    got.expect("no Reload within a minute");
}

/// Drops the events a stream holds.
fn drain_events(sub: &mut Subscription) {
    while sub.rx.try_recv().is_ok() {}
}

/// `view`'s write of `body` into the fixture claim, as the daemon's writer runs it; landed when
/// `landed`.
fn edit_claim_on_writer(
    sh: &std::sync::Arc<Shared>,
    claim: &str,
    view: &str,
    body: String,
    landed: bool,
) {
    let (claim, view) = (claim.to_string(), view.to_string());
    write_typed(&*sh.engine(), move |r| {
        write(
            r,
            &view,
            json!([{"op": "update", "id": claim, "body": body}]),
        )?;
        if landed {
            land(r, &view)?;
        }
        Ok(())
    })
    .unwrap_or_else(|e| panic!("the claim edit failed: {e}"));
}

/// What `LiveSite::refresh` does after a build, as the public functions give it: the diff of the
/// two builds, then to each stream (one per page of `pages`) a `Reload` when its page changed,
/// else the new label and header when either changed, else nothing. A full queue drops the event, as the
/// site drops the stream. Returns how many events were sent.
fn fan_out(
    old: &rdy_render::live::LiveBuild,
    new: &rdy_render::live::LiveBuild,
    pages: &[String],
    txs: &[tokio::sync::mpsc::Sender<LiveEvent>],
) -> usize {
    let change = rdy_render::live::diff(old, new);
    let mut sent = 0;
    for (page, tx) in pages.iter().zip(txs) {
        let event = if change.reload.contains(page) {
            Some(LiveEvent::Reload)
        } else {
            change.label.clone().map(|text| LiveEvent::Label {
                text,
                html: new.header.clone(),
            })
        };
        if let Some(event) = event
            && tx.try_send(event).is_ok()
        {
            sent += 1;
        }
    }
    sent
}

/// The site ops, on a real daemon over a copy of the project at `proj` (their landings would
/// move the project the later ops open). `sfx` names the tier (`""` or `_50k`); `docs` and `fx`
/// are the tree's doc paths and the fixture. The daemon is held up for the whole run (see
/// [`site_daemon_start`]).
///
/// - `site_event_after_land`: one subscription on the page of the fixture doc, and a body edit of
///   it written and landed through the writer; the time runs from just before the write to the
///   page's `Reload`, which the site worker sends.
/// - `site_event_after_view_write`: the same on the page of view `sev`, and a commit into it.
/// - `site_fanout_32`: two builds of canon on either side of a landing that changes one page,
///   made outside the timer; the time is `diff` of the two and one send per stream to 32
///   bounded queues, with the events the site worker would send (see `LiveSite::refresh`).
/// - `site_get_page`: `GET` of the longest doc page from a warm build.
fn site_ops(
    proj: &std::path::Path,
    parent: &std::path::Path,
    docs: &[String],
    fx: &Fixture,
    sfx: &str,
    runs: &Runs,
) -> Vec<Measure> {
    let copy = parent.join(format!("p-site{sfx}"));
    copy_project(proj, &copy);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime");
    let (run, hold) = site_daemon_start(&copy, Duration::from_secs(60));
    // the site address is set before `ready`
    drop(rt.block_on(daemon_ready(&copy)));
    let sh = std::sync::Arc::clone(run.shared());
    let claim = fx.claim.to_string();
    let page = format!("{}.html", fx.doc_path);
    let canon = SiteTarget::Source(ScopeRef::Canon);
    let mut out = vec![];

    let b = sh.site.refresh(&sh, &canon).expect("canon builds");
    assert!(b.live.revs.contains_key(&page), "no page {page}");
    let mut sub = sh
        .site
        .subscribe(&sh, &canon, &page, &b.live.revs[&page], &b.live.label_rev)
        .unwrap_or_else(|_| panic!("the site is busy"));
    out.push(measure_timed(
        &format!("site_event_after_land{sfx}"),
        runs.write,
        |i| {
            drain_events(&mut sub);
            let s = Instant::now();
            edit_claim_on_writer(
                &sh,
                &claim,
                &format!("sel-{i}"),
                format!("Landed {i}."),
                true,
            );
            await_reload(&rt, &mut sub);
            let took = s.elapsed();
            // let the worker finish what the run's other publishes started, outside the timer
            sh.site.refresh(&sh, &canon).expect("canon builds");
            took
        },
    ));
    drop(sub);

    let view = SiteTarget::Source(ScopeRef::View("sev".into()));
    edit_claim_on_writer(&sh, &claim, "sev", "Seed.".into(), false);
    // a view is a review target: its page renders on request, with no whole build
    let p = sh
        .site
        .review_page(&sh, &view, &page)
        .expect("the view renders")
        .unwrap_or_else(|| panic!("no page {page} in the view"));
    let mut sub = sh
        .site
        .subscribe(&sh, &view, &page, p.rev.as_deref().unwrap(), &p.label_rev)
        .unwrap_or_else(|_| panic!("the site is busy"));
    out.push(measure_timed(
        &format!("site_event_after_view_write{sfx}"),
        runs.write,
        |i| {
            drain_events(&mut sub);
            let s = Instant::now();
            edit_claim_on_writer(&sh, &claim, "sev", format!("Committed {i}."), false);
            await_reload(&rt, &mut sub);
            let took = s.elapsed();
            sh.site
                .review_page(&sh, &view, &page)
                .expect("the view renders");
            took
        },
    ));
    drop(sub);

    // the fan-out alone: the builds on either side of a landing are made outside the timer, on a
    // site of its own (no worker), and only the diff and the sends are timed
    let site = LiveSite::new();
    let mut pages: Vec<String> = vec![page.clone()];
    pages.extend(
        site.refresh(&sh, &canon)
            .expect("canon builds")
            .live
            .revs
            .keys()
            .filter(|p| **p != page)
            .take(31)
            .cloned(),
    );
    // a tree of fewer pages has several streams on a page, as several tabs would
    let pages: Vec<String> = pages.iter().cycle().take(32).cloned().collect();
    out.push(measure_timed(
        &format!("site_fanout_32{sfx}"),
        runs.view_ops,
        |i| {
            let old = site.refresh(&sh, &canon).expect("canon builds");
            edit_claim_on_writer(
                &sh,
                &claim,
                &format!("sfo-{i}"),
                format!("Fanned {i}."),
                true,
            );
            site.published();
            let new = site.refresh(&sh, &canon).expect("canon builds");
            let (txs, mut rxs): (Vec<_>, Vec<_>) = pages
                .iter()
                .map(|_| tokio::sync::mpsc::channel::<LiveEvent>(STREAM_QUEUE))
                .unzip();
            let s = Instant::now();
            let sent = fan_out(&old.live, &new.live, &pages, &txs);
            let took = s.elapsed();
            assert!(
                sent > 0,
                "the landing changed a page: the op times a fan-out"
            );
            assert_eq!(
                rxs[0].try_recv(),
                Ok(LiveEvent::Reload),
                "the edited page is told to reload"
            );
            took
        },
    ));

    let base = match &sh.site_info.get().expect("the site info").url {
        Ok(url) => url.clone(),
        Err(e) => panic!("the daemon has no site: {e}"),
    };
    let b = sh.site.refresh(&sh, &canon).expect("canon builds");
    let longest = docs
        .iter()
        .max_by_key(|d| b.live.files.get(&format!("{d}.html")).map_or(0, Vec::len))
        .expect("a doc");
    let url = format!("{base}{longest}.html");
    // one untimed request, so the timed ones read a warm build
    assert_eq!(
        crate::http::get(&url).status,
        200,
        "GET {url} (transport: {})",
        crate::http::last_transport()
    );
    out.push(measure(&format!("site_get_page{sfx}"), 50, |_| {
        let got = crate::http::get(&url);
        assert_eq!(got.status, 200, "GET {url} (transport: {})", got.transport);
    }));

    drop(rt);
    drop(hold);
    daemon_stop(run);
    std::fs::remove_dir_all(&copy).ok();
    out
}

/// Cold open: a fresh handle on the project, then the first read of canon.
fn tier_cold_open(out: &mut Vec<Measure>, proj: &std::path::Path, sfx: &str, runs: usize) {
    out.push(measure(&format!("cold_open{sfx}"), runs, |_| {
        let r = Rdy::open(proj).expect("open");
        r.read().materialized(&Scope::Canon).expect("canon");
    }));
}

/// The fixed workload: a ~10k-block tree project (ids seeded, so it is identical every run),
/// timed op by op; with `RDY_QA_DEEP=1`, then the same ops on a ~50k-block project under the
/// `_50k` names. Takes a few minutes in release (every write fsyncs).
/// The four check ops (D-JQD5X), in their order: reported with no ceiling (D-PACK3). They show what a person's ordinary use costs; they tune no fixed cap.
pub const CK10_OPS: [&str; 4] = [
    "check_rules_change",
    "check_rules_propose",
    "check_request_case",
    "check_queue",
];

/// How many pack rules the check ops' project holds.
const CHECK_RULES: usize = 16;
/// How many claims reference the edited claim of `check_rules_change`.
const CHECK_NEIGHBOURS: usize = 20;
/// The blocks of `check_rules_propose`'s change set.
const CHECK_PROPOSE_BLOCKS: usize = 100;
/// The editorial blocks of `check_request_case`'s case.
const CHECK_CASE_BLOCKS: usize = 20;
/// The durable requests of `check_queue`, and how many of them are answered.
const CHECK_QUEUE_REQUESTS: usize = 1_000;
const CHECK_QUEUE_ANSWERED: usize = 500;

/// The pack of the check ops: `rdy-standard` with a `checked` field on claims and
/// `CHECK_RULES` advisory rules that every block passes, over four selections.
fn check_pack() -> String {
    let selects = [
        "type = claim",
        "type = section",
        "type = doc",
        "trait = normative",
    ];
    let requires = ["not fields.checked = false", "not lifecycle = deprecated"];
    let rules: String = (0..CHECK_RULES)
        .map(|k| {
            format!(
                "  - name: rule-{k}\n    select: {}\n    require: {}\n    message: rule {k} fails\n    fix: repair rule {k}\n",
                selects[k % selects.len()],
                requires[k % requires.len()]
            )
        })
        .collect();
    format!(
        "name: perf-checks\nversion: \"1\"\nextends: rdy-standard\nblock_types:\n  claim:\n    prefix: c\n    traits: [normative, describes]\n    body: required\n    fields:\n      checked: {{ kind: bool }}\nrules:\n{rules}"
    )
}

/// The facts of the check ops' fixtures, reported beside the timings and asserted by the unit
/// test (never a duration).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckFixture {
    /// Blocks in canon.
    pub blocks: usize,
    /// Pack rules.
    pub rules: usize,
    /// Durable requests, answered requests, and the requests the reviewer may claim.
    pub requests: usize,
    pub answered: usize,
    pub eligible: usize,
}

/// The check ops' queue (`check_queue`): agent `agent:a` creates `CHECK_QUEUE_REQUESTS` proposed
/// decisions in view `a` in one write; it runs `decision_review` on all but one (author-run
/// requests, which only it may answer) and answers the first `CHECK_QUEUE_ANSWERED` with a pass;
/// it requests an independent review of the last. So a reviewer finds exactly one eligible
/// request. Returns the engine, the reviewer's session and the fixture's counts.
fn check_queue_fixture(
    r: Rdy,
    section: &BlockId,
) -> (rdy_engine::engine::Local, Session, CheckFixture) {
    use rdy_engine::check::api::{ReviewRequest, run_review};
    use rdy_engine::semantic::api::run_review_submit;
    use rdy_engine::semantic::submit::ReviewSubmitRequest;
    let a = crate::fixtures::agent("agent:a", Some("a"));
    let mut r = r;
    let ops: Vec<_> = (0..CHECK_QUEUE_REQUESTS)
        .map(|k| {
            json!({"op": "create", "type": "decision", "id": format!("$d{k}"), "parent": section.to_string(),
                "fields": {"statement": format!("Queue decision {k}"), "status": "proposed", "needs_content": false}})
        })
        .collect();
    let made = crate::fixtures::write_as(&mut r, &a, "a", json!(ops)).expect("the decisions");
    let decisions: Vec<String> = (0..CHECK_QUEUE_REQUESTS)
        .map(|k| made.created[&format!("$d{k}")].clone())
        .collect();
    let engine = rdy_engine::engine::Local::new(r);
    let mut answered = 0;
    for (k, d) in decisions.iter().enumerate() {
        let last = k + 1 == CHECK_QUEUE_REQUESTS;
        let req = if last {
            json!({"op": "request", "check": "decision_review", "subject": d})
        } else {
            json!({"op": "run", "check": "decision_review", "subject": d})
        };
        let req = ReviewRequest::from_value(req).expect("a request");
        let v = run_review(&engine, &a, "human:perf", false, None, req).expect("a request");
        if !last && answered < CHECK_QUEUE_ANSWERED {
            let pass: ReviewSubmitRequest = serde_json::from_value(
                json!({"request": v["request"], "case_hash": v["case_hash"], "verdict": "pass"}),
            )
            .expect("a pass");
            run_review_submit(&engine, &a, pass).expect("the author's pass");
            answered += 1;
        }
    }
    let reviewer =
        Session::agent("agent:r".into(), Some("r".into()), Role::Reviewer).expect("a reviewer");
    let st = rdy_engine::engine::Engine::read(&engine);
    let mut requests = 0;
    let mut answers = 0;
    st.reader()
        .for_each_check_request(st.seq(), |_, _| {
            requests += 1;
            Ok(())
        })
        .expect("the requests");
    st.reader()
        .for_each_check_review(st.seq(), |_, _| {
            answers += 1;
            Ok(())
        })
        .expect("the verdicts");
    let blocks = st.materialized(&Scope::Canon).expect("canon").len();
    drop(st);
    // the reviewer's eligible requests: claimed one by one, then every lease released
    let owner = 7;
    let mut eligible = 0;
    while claim_next(&engine, &reviewer, owner).is_some() {
        eligible += 1;
    }
    rdy_engine::engine::Engine::leases(&engine).release_owner(owner);
    (
        engine,
        reviewer,
        CheckFixture {
            blocks,
            rules: 0,
            requests,
            answered: answers,
            eligible,
        },
    )
}

/// `rdy_review_next {kind: decision_review}` for `reviewer` as lease owner `owner`: the request it
/// claimed, if any.
fn claim_next(
    engine: &rdy_engine::engine::Local,
    reviewer: &Session,
    owner: u64,
) -> Option<String> {
    use rdy_engine::semantic::api::{ReviewNextRequest, run_review_next};
    let v = run_review_next(
        engine,
        reviewer,
        owner,
        ReviewNextRequest {
            kind: "decision_review".into(),
        },
    )
    .expect("review next");
    v["request"].as_str().map(str::to_string)
}

/// The check ops (D-JQD5X), all reported with no ceiling (`CK10_OPS`). Each runs on a project of
/// its own under `parent`: a 10k project with the `CHECK_RULES` rules for the two rule ops, a
/// small project for the case and the queue. Returns the rule project's fixture facts.
fn tier_checks(out: &mut Vec<Measure>, parent: &std::path::Path, runs: &Runs) -> CheckFixture {
    use rdy_engine::check::api::{ReviewRequest, run_review};
    // 10 folders x 10 docs x 97 claims, as the workload's project, with the rules
    let proj = parent.join("checks");
    std::fs::create_dir_all(&proj).expect("mkdir");
    let docs = testkit::generate_tree(&proj, 10, 10, 97);
    crate::packs::use_pack(&proj, "perf-checks", &check_pack(), "");
    let mut r = Rdy::open(&proj).expect("open the check project");
    land(&mut r, "work").expect("land work");
    let fx = fixture(&r, &docs);
    let section = fx.section.to_string();
    // the edited claim and its one-link neighbours, in canon
    let target = fx.claim.to_string();
    let ops: Vec<_> = (0..CHECK_NEIGHBOURS)
        .map(|k| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Neighbour {k} builds on {{{{{target}}}}}.")}))
        .collect();
    write(&mut r, "work", json!(ops)).expect("the neighbours");
    land(&mut r, "work").expect("land the neighbours");
    let blocks = r.read().materialized(&Scope::Canon).expect("canon").len();
    let engine = rdy_engine::engine::Local::new(r);
    // check_rules_change: the write and its report, on_change checks included
    let b = crate::fixtures::agent("agent:b", Some("rb"));
    out.push(measure(CK10_OPS[0], runs.write, |i| {
        let v = reported_write(&engine, &b, "rb", &fx.claim, format!("Edited {i}."));
        assert!(v["on_change"]["checks"].is_array(), "the checks: {v}");
    }));
    // check_rules_propose: a fresh view of 100 creates per run, written outside the timer
    out.push(measure_timed(CK10_OPS[1], runs.view_ops, |i| {
        let view = format!("cp{i}");
        let ops: Vec<_> = (0..CHECK_PROPOSE_BLOCKS)
            .map(|k| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Proposed {i} claim {k}.")}))
            .collect();
        let v = view.clone();
        write_typed(&engine, move |r| write(r, &v, json!(ops))).expect("the change set");
        let s = Instant::now();
        let p = write_typed(&engine, move |r| {
            r.propose(&writer(), &view, &view, Some(crate::intake::TEST_SUMMARY))
        })
        .expect("propose");
        let took = s.elapsed();
        std::hint::black_box(p);
        took
    }));
    drop(engine);

    // check_request_case: one change of 20 editorial blocks per run, written outside the timer
    let (case_proj, mut r, cfx) = coord_project(parent, "check-case");
    let a = crate::fixtures::agent("agent:a", Some("a"));
    let changes: Vec<String> = (0..runs.write)
        .map(|i| {
            let ops: Vec<_> = (0..CHECK_CASE_BLOCKS)
                .map(|k| json!({"op": "create", "type": "claim", "parent": cfx.section.to_string(), "body": format!("Case {i} words rule {k} plainly.")}))
                .collect();
            let w = r
                .write(
                    &a,
                    rdy_engine::WriteRequest {
                        view: "a".into(),
                        ops: crate::fixtures::parse_test_ops(json!(ops)).expect("ops"),
                        justification: Some(rdy_model::Justification::Editorial {
                            class: rdy_model::EditorialClass::Clarify,
                            reason: "a plainer wording".into(),
                        }),
                        message: String::new(),
                    },
                )
                .expect("the editorial change");
            w.change
        })
        .collect();
    let engine = rdy_engine::engine::Local::new(r);
    out.push(measure(CK10_OPS[2], runs.write, |i| {
        let req = ReviewRequest::from_value(
            json!({"op": "run", "check": "meaning_preservation", "subject": changes[i]}),
        )
        .expect("a run");
        let v = run_review(&engine, &a, "human:perf", false, None, req).expect("the run");
        assert_eq!(
            v["case"]["blocks"].as_array().map(Vec::len),
            Some(CHECK_CASE_BLOCKS),
            "the case: {v}"
        );
    }));
    drop(engine);
    drop(case_proj);

    // check_queue: the reviewer lists the open requests and claims the one eligible request;
    // the lease is released outside the timer
    let (_queue_proj, r, qfx) = coord_project(parent, "check-queue");
    let (engine, reviewer, queue) = check_queue_fixture(r, &qfx.section);
    let owner = 11;
    out.push(measure_timed(CK10_OPS[3], runs.read, |_| {
        let s = Instant::now();
        let list = run_review(
            &engine,
            &reviewer,
            "human:perf",
            false,
            None,
            ReviewRequest::from_value(json!({"op": "list", "open": true})).expect("a list"),
        )
        .expect("the list");
        let got = claim_next(&engine, &reviewer, owner);
        let took = s.elapsed();
        assert!(got.is_some(), "the eligible request");
        std::hint::black_box(list);
        rdy_engine::engine::Engine::leases(&engine).release_owner(owner);
        took
    }));
    eprintln!(
        "check ops: {blocks} blocks, {CHECK_RULES} rules; queue {} requests, {} answered, {} eligible",
        queue.requests, queue.answered, queue.eligible
    );
    CheckFixture {
        blocks,
        rules: CHECK_RULES,
        ..queue
    }
}

// ---- check modules (D-QVTJ9) ----

/// The five check-module rows, each with a fixed p95 ceiling ([`spec_ceiling_ms`]) chosen by
/// judgement and never compared with a baseline: [`tier_wasm_checks`] measures them in the
/// typical workload.
pub const WASM_OPS: [&str; 5] = [
    "wasm_pack_load_8m",
    "wasm_check_10k",
    "wasm_check_depth3_1k",
    "wasm_pending_counts_10k",
    "wasm_pack_structural_12m",
];

/// The sizes of the check-module workloads: [`WASM_BENCH`] on the bench, smaller ones in the
/// tests, which check counts only.
#[derive(Clone, Copy, Debug)]
struct WasmRecipe {
    /// Timed runs of each row.
    runs: usize,
    /// The distinct modules of the pack-load pack, and the bytes of each.
    modules: usize,
    module_bytes: usize,
    /// The claims of the check project, each with a body of `body_bytes`; every
    /// `mark_every`th holds the mark, which the check module fails.
    claims: usize,
    body_bytes: usize,
    mark_every: usize,
    /// The perf tree of the depth-3 row (folders, docs per folder, claims per doc) and the
    /// claims it selects.
    tree: (usize, usize, usize),
    deep: usize,
    /// The bytes of the structural pack file.
    structural_bytes: usize,
}

/// The bench's recipe: 8 MiB of modules, 10,000 claims of 1 KiB, the 10k perf tree, a 12 MiB
/// pack file.
const WASM_BENCH: WasmRecipe = WasmRecipe {
    runs: 5,
    modules: 8,
    module_bytes: 1_048_576,
    claims: 10_000,
    body_bytes: 1024,
    mark_every: 1000,
    tree: (10, 10, 97),
    deep: 1000,
    structural_bytes: 12 * 1_048_576,
};

/// What the check-module workloads did, counted outside their timers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WasmFacts {
    /// The module rules each pack-load sample compiled, and their bytes.
    compiled: usize,
    compiled_bytes: usize,
    /// The module runs and inputs of the last sample of each selection row.
    check_runs: u64,
    check_inputs: usize,
    deep_runs: u64,
    deep_inputs: usize,
    /// The depth-3 inputs that reach the 1 MiB input cap: some neighbours left out.
    deep_capped: usize,
    /// The rule rows of the open proposal, as its card and the uncached scan give them.
    pending_rows: usize,
    /// The module rules and decoded bytes the structural read resolved.
    structural_rules: usize,
    structural_bytes: usize,
}

/// A small encoder of check modules: the exports `memory`, `rdy_alloc` and `rdy_check_v1`.
mod guest {
    pub const I32: u8 = 0x7f;
    pub const I64: u8 = 0x7e;

    pub fn leb(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    pub fn sleb(mut v: i64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0) {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    pub fn i32c(v: i32, out: &mut Vec<u8>) {
        out.push(0x41);
        sleb(i64::from(v), out);
    }

    /// `i64.const` of the result for the output at `at`, `len` bytes long.
    pub fn result(at: u32, len: u32, out: &mut Vec<u8>) {
        out.push(0x42);
        sleb(((u64::from(at) << 32) | u64::from(len)) as i64, out);
    }

    fn with_len(bytes: &[u8], out: &mut Vec<u8>) {
        leb(bytes.len() as u64, out);
        out.extend_from_slice(bytes);
    }

    /// A function body: one run of `locals` `i32` locals, then `code`, then `end`.
    pub fn body(locals: u64, code: &[u8]) -> Vec<u8> {
        let mut inner = vec![];
        if locals == 0 {
            inner.push(0);
        } else {
            inner.extend([1]);
            leb(locals, &mut inner);
            inner.push(I32);
        }
        inner.extend_from_slice(code);
        inner.push(0x0b);
        let mut out = vec![];
        with_len(&inner, &mut out);
        out
    }

    /// A module: type 0 `(i32) -> i32`, type 1 `(i32, i32) -> i64`, type 2 `() -> ()`; function 0
    /// `rdy_alloc` (type 0) and function 1 `rdy_check_v1` (type 1), each with one `i32` local
    /// after its parameters, then `extra` functions of type 2, given as their bodies; one memory
    /// of one page; `data` at its offsets.
    pub fn module(alloc: &[u8], check: &[u8], extra: &[Vec<u8>], data: &[(u32, &[u8])]) -> Vec<u8> {
        let section = |id: u8, body: &[u8], out: &mut Vec<u8>| {
            out.push(id);
            with_len(body, out);
        };
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        section(
            1,
            &[
                3, 0x60, 1, I32, 1, I32, 0x60, 2, I32, I32, 1, I64, 0x60, 0, 0,
            ],
            &mut out,
        );
        let mut funcs = vec![];
        leb(2 + extra.len() as u64, &mut funcs);
        funcs.extend([0, 1]);
        funcs.extend(std::iter::repeat_n(2, extra.len()));
        section(3, &funcs, &mut out);
        section(5, &[1, 0, 1], &mut out);
        let mut exports = vec![3];
        for (name, kind, index) in [
            ("memory", 2, 0),
            ("rdy_alloc", 0, 0),
            ("rdy_check_v1", 0, 1),
        ] {
            with_len(name.as_bytes(), &mut exports);
            exports.extend([kind, index]);
        }
        section(7, &exports, &mut out);
        let mut code = vec![];
        leb(2 + extra.len() as u64, &mut code);
        code.extend(body(1, alloc));
        code.extend(body(1, check));
        for f in extra {
            code.extend_from_slice(f);
        }
        section(10, &code, &mut out);
        let mut segs = vec![];
        leb(data.len() as u64, &mut segs);
        for (at, bytes) in data {
            segs.push(0);
            i32c(*at as i32, &mut segs);
            segs.push(0x0b);
            with_len(bytes, &mut segs);
        }
        section(11, &segs, &mut out);
        out
    }

    pub const PASS: &[u8] = b"{\"pass\":true}";
    pub const FAIL: &[u8] = b"{\"pass\":false}";

    /// The `rdy_alloc` of the check modules: it grows the memory to hold `n` bytes at 1024 and
    /// returns 1024.
    pub fn growing_alloc() -> Vec<u8> {
        let mut c = vec![];
        // pages = (n + 1024 + 65535) >> 16; grow by pages - memory.size when that is above 0
        c.extend([0x20, 0]);
        i32c(1024 + 65_535, &mut c);
        c.extend([0x6a]);
        i32c(16, &mut c);
        c.extend([0x76, 0x3f, 0x00, 0x6b, 0x21, 1, 0x20, 1]);
        i32c(0, &mut c);
        c.extend([0x4a, 0x04, 0x40, 0x20, 1, 0x40, 0x00, 0x1a, 0x0b]);
        i32c(1024, &mut c);
        c
    }

    /// A module that passes at once, whatever its input.
    pub fn pass() -> Vec<u8> {
        let mut check = vec![];
        result(0, PASS.len() as u32, &mut check);
        module(&growing_alloc(), &check, &[], &[(0, PASS)])
    }

    /// A module that reads every byte of its input: it fails an input that holds `~!~`, with the
    /// rule's words, and passes any other.
    pub fn reader() -> Vec<u8> {
        let mut c = vec![0x02, 0x40, 0x03, 0x40];
        // i + 3 > len: done
        c.extend([0x20, 2]);
        i32c(3, &mut c);
        c.extend([0x6a, 0x20, 1, 0x4b, 0x0d, 1]);
        for (offset, byte) in [(0u8, b'~'), (1, b'!'), (2, b'~')] {
            c.extend([0x20, 0, 0x20, 2, 0x6a, 0x2d, 0x00, offset]);
            i32c(i32::from(byte), &mut c);
            c.push(0x46);
            if offset > 0 {
                c.push(0x71);
            }
        }
        c.extend([0x04, 0x40]);
        result(64, FAIL.len() as u32, &mut c);
        c.extend([0x0f, 0x0b, 0x20, 2]);
        i32c(1, &mut c);
        c.extend([0x6a, 0x21, 2, 0x0c, 0, 0x0b, 0x0b]);
        result(0, PASS.len() as u32, &mut c);
        module(&growing_alloc(), &c, &[], &[(0, PASS), (64, FAIL)])
    }

    /// A module of exactly `len` bytes that passes at once, distinct for each `seed`: its bulk is
    /// functions of real code (constants added and dropped), every body validated and
    /// translated at load. `len` is at least 4,096 and below 2 MiB.
    pub fn bulky(seed: u32, len: usize) -> Vec<u8> {
        assert!((4096..2_097_152).contains(&len), "{len}");
        let filler = |k: usize, groups: usize, nops: usize| -> Vec<u8> {
            let mut c = vec![];
            for g in 0..groups {
                i32c(((seed as usize + k + g) % 64) as i32, &mut c);
                i32c(((seed as usize * 7 + g) % 64) as i32, &mut c);
                c.extend([0x6a, 0x1a]);
            }
            c.extend(std::iter::repeat_n(0x01, nops));
            body(0, &c)
        };
        let mut alloc = vec![];
        i32c(1024 + (seed % 1024) as i32, &mut alloc);
        let mut check = vec![];
        result(0, PASS.len() as u32, &mut check);
        let build = |extra: &[Vec<u8>]| module(&alloc, &check, extra, &[(0, PASS)]);
        // full fillers of 170 groups (1,020 code bytes) while a last filler of at least 200
        // nops still leaves 2,000 bytes; that last one takes more nops to the exact length (its
        // body's length stays two bytes long, so each nop adds one byte)
        let mut extra: Vec<Vec<u8>> = vec![];
        let room = |extra: &mut Vec<Vec<u8>>| {
            extra.push(filler(extra.len(), 0, 200));
            let room = len as i64 - build(extra).len() as i64;
            extra.pop();
            room
        };
        while room(&mut extra) >= 2_000 {
            extra.push(filler(extra.len(), 170, 0));
        }
        let more = usize::try_from(room(&mut extra)).expect("room for the last filler");
        extra.push(filler(extra.len(), 0, 200 + more));
        let out = build(&extra);
        assert_eq!(out.len(), len, "the module's length");
        out
    }
}

/// Standard base64 with padding, as a pack file holds a module.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ABC[((n >> (18 - 6 * i)) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// A pack of module rules on claims, each `(name, module)`: its base64 in 76-column lines of a
/// literal block, which the load reads without the line breaks.
fn module_pack(name: &str, rules: &[(String, Vec<u8>)]) -> String {
    let mut yaml = format!("name: {name}\nversion: \"1\"\nextends: rdy-standard\nrules:\n");
    for (rule, module) in rules {
        yaml.push_str(&format!(
            "  - name: {rule}\n    select: type = claim\n    message: {rule} fails\n    fix: repair {rule}\n    module: |\n"
        ));
        let text = base64(module);
        for line in text.as_bytes().chunks(76) {
            yaml.push_str("      ");
            yaml.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
            yaml.push('\n');
        }
    }
    yaml
}

/// A project at `dir` on pack `name`, its file `yaml`; the store is made, then closed.
fn pack_project(dir: &std::path::Path, name: &str, yaml: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    drop(Rdy::init(dir, "rdy-standard").expect("init"));
    crate::packs::use_pack(dir, name, yaml, "");
}

/// The module rules of `pack`, with their decoded bytes.
fn module_rules(pack: &rdy_schema::Pack) -> Vec<usize> {
    pack.rules
        .iter()
        .filter_map(|r| match &r.test {
            rdy_schema::RuleTestSpec::Module(m) => Some(m.module.len()),
            rdy_schema::RuleTestSpec::Filter { .. } => None,
        })
        .collect()
}

/// The check project: `claims` claims in canon, a hundred per doc, ten docs per folder, each
/// body `body_bytes` long, every `mark_every`th marked; then the pack of one module rule, `read`,
/// running [`guest::reader`]. Returns the claims' ids.
fn wasm_check_project(dir: &std::path::Path, recipe: &WasmRecipe) -> (Rdy, Vec<BlockId>) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let mut r = Rdy::init(dir, "rdy-standard").expect("init");
    let mut ids = vec![];
    let mut folder = String::new();
    for doc in 0..recipe.claims.div_ceil(100) {
        if doc % 10 == 0 {
            let w = write(
                &mut r,
                "work",
                json!([{"op": "create", "type": "folder", "fields": {"name": format!("area-{}", doc / 10)}}]),
            )
            .expect("folder");
            folder = w.created["op0"].clone();
        }
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "parent": folder, "fields": {"name": format!("doc-{doc}"), "title": format!("Doc {doc}"), "doc_type": "constraints"}}),
            json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Constraints"}}),
        ];
        let first = doc * 100;
        let last = (first + 100).min(recipe.claims);
        for c in first..last {
            let mark = if c % recipe.mark_every == recipe.mark_every - 1 {
                " ~!~"
            } else {
                ""
            };
            let mut body = format!("Claim {c} of doc {doc}{mark}.");
            while body.len() + 5 <= recipe.body_bytes {
                body.push_str(" word");
            }
            while body.len() < recipe.body_bytes {
                body.push('.');
            }
            ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{c}"), "parent": "$s", "body": body}));
        }
        let w = write(&mut r, "work", json!(ops)).expect("claims");
        ids.extend((first..last).map(|c| BlockId::parse(&w.created[&format!("$c{c}")]).unwrap()));
    }
    land(&mut r, "work").expect("land the claims");
    drop(r);
    crate::packs::use_pack(
        dir,
        "perf-wasm",
        &module_pack("perf-wasm", &[("read".into(), guest::reader())]),
        "",
    );
    let r = Rdy::open(dir).expect("open the check project");
    ids.sort();
    (r, ids)
}

/// The only module rule of `r`'s loaded pack.
fn the_module_rule(
    rules: &rdy_engine::check::rules::CompiledRules,
) -> (&str, &rdy_engine::check::rules::ModuleRule) {
    let [rule] = rules.rules() else {
        panic!("one rule");
    };
    let rdy_engine::check::rules::CompiledRuleTest::Module(m) = &rule.test else {
        panic!("a module rule");
    };
    (&rule.name, m)
}

/// One selection sample: each of `ids` judged in `scope` of `r` by the loaded pack's one module
/// rule, its compilation reused, a new rule budget and an empty cache, so each block gets an input
/// and an instance. The time of the judging alone; the runs and inputs it made; whether every
/// block passed or failed on the module's own answer (none ran out of fuel).
fn wasm_select_sample(r: &Rdy, scope: &Scope, ids: &[BlockId]) -> (Duration, u64, usize) {
    use rdy_engine::check::module_input::{ModuleState, encode_input};
    use rdy_engine::check::module_run::{
        Judgement, RuleBudget, judge_module, module_runs_on_this_thread_for_tests,
    };
    let st = r.read();
    let m = st.materialized(scope).expect("the scope");
    let g = st.graph(scope).expect("its graph");
    let rules = st.compiled_rules().expect("the compiled rules");
    let (name, rule) = the_module_rule(&rules);
    let empty = rdy_engine::check::rules::CompiledRules::empty();
    let (runs, s) = (module_runs_on_this_thread_for_tests(), Instant::now());
    let ms = ModuleState::new(st.pack(), &m, &g, st.area_matcher());
    let mut budget = RuleBudget::new();
    let inputs = std::cell::Cell::new(0usize);
    let mut answered = 0usize;
    for id in ids {
        let input = || {
            inputs.set(inputs.get() + 1);
            encode_input(&ms, name, rule.args(), id, rule.depth()).ok()
        };
        let j = judge_module(name, rule, empty.cache(), &mut budget, input).expect("no host fault");
        answered += usize::from(matches!(j, Judgement::Pass | Judgement::Fail { .. }));
    }
    let took = s.elapsed();
    assert_eq!(
        answered,
        ids.len(),
        "every block gets the module's own answer"
    );
    assert!(
        budget.remaining() > 0,
        "the guest fuel stays below the rule's"
    );
    (
        took,
        module_runs_on_this_thread_for_tests() - runs,
        inputs.get(),
    )
}

/// The check-module rows ([`WASM_OPS`]), each with a fixed ceiling, on projects of their own
/// under `parent`. Setup stays outside every timer.
fn tier_wasm_checks(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    recipe: &WasmRecipe,
) -> WasmFacts {
    use rdy_engine::check::module_run::module_runs_on_this_thread_for_tests;
    let mut facts = WasmFacts::default();
    // wasm_pack_load_8m: resolve, decode, validate and compile the distinct modules, a cold
    // compiler for every sample (nothing compiled is kept from the last one)
    let rules: Vec<(String, Vec<u8>)> = (0..recipe.modules)
        .map(|k| {
            (
                format!("load-{k}"),
                guest::bulky(k as u32, recipe.module_bytes),
            )
        })
        .collect();
    let yaml = module_pack("perf-load", &rules);
    let load = parent.join("wasm-load");
    pack_project(&load, "perf-load", &yaml);
    out.push(measure_timed("wasm_pack_load_8m", recipe.runs, |_| {
        let s = Instant::now();
        let (pack, compiled) = rdy_engine::project_pack_compiled(&load).expect("the pack loads");
        let took = s.elapsed();
        facts.compiled = compiled.rules().len();
        facts.compiled_bytes = module_rules(&pack).iter().sum();
        took
    }));
    assert_eq!(facts.compiled, recipe.modules);
    assert_eq!(facts.compiled_bytes, recipe.modules * recipe.module_bytes);

    // wasm_pack_structural_12m: the same modules in a pack file of exactly the recipe's bytes
    // (comment lines make up the rest), read, parsed, resolved and decoded; no module compiles
    let mut text = yaml;
    assert!(text.len() + 2 <= recipe.structural_bytes, "{}", text.len());
    let mut pad = recipe.structural_bytes - text.len();
    while pad > 0 {
        let line = pad.min(1001);
        text.push('#');
        text.push_str(&" ".repeat(line.saturating_sub(2)));
        if line > 1 {
            text.push('\n');
        }
        pad -= line;
    }
    assert_eq!(text.len(), recipe.structural_bytes);
    let structural = parent.join("wasm-structural");
    pack_project(
        &structural,
        "perf-structural",
        &text.replace("perf-load", "perf-structural"),
    );
    let compilations = rdy_engine::check::rules::module_compilations_on_this_thread_for_tests;
    let read = || rdy_engine::project_pack(&structural).expect("the structural read");
    let sample = |_| {
        let compiles = compilations();
        let s = Instant::now();
        let pack = read();
        let took = s.elapsed();
        assert_eq!(compilations(), compiles, "no module compiles");
        let decoded = module_rules(&pack);
        facts.structural_rules = decoded.len();
        facts.structural_bytes = decoded.iter().sum();
        took
    };
    let row = measure_timed("wasm_pack_structural_12m", recipe.runs, sample);
    out.push(row);
    assert_eq!(
        (facts.structural_rules, facts.structural_bytes),
        (recipe.modules, recipe.modules * recipe.module_bytes)
    );

    // wasm_check_10k: one rule over every claim at depth 1, each body read by the module
    let (mut r, ids) = wasm_check_project(&parent.join("wasm-check"), recipe);
    assert_eq!(ids.len(), recipe.claims);
    out.push(measure_timed("wasm_check_10k", recipe.runs, |_| {
        let (took, runs, inputs) = wasm_select_sample(&r, &Scope::Canon, &ids);
        (facts.check_runs, facts.check_inputs) = (runs, inputs);
        took
    }));
    assert_eq!(
        (facts.check_runs, facts.check_inputs),
        (recipe.claims as u64, recipe.claims)
    );

    // wasm_pending_counts_10k: an open proposal of one edit, whose landing projection holds every
    // claim; the counts read on a new snapshot after a warm one, which runs no module
    write(
        &mut r,
        "edit",
        json!([{"op": "update", "id": ids[0].to_string(), "body": "An edited claim."}]),
    )
    .expect("the edit");
    let p = r
        .propose(&writer(), "edit", "edit", Some(crate::intake::TEST_SUMMARY))
        .expect("propose");
    let q = PendingQuery {
        person: crate::intake::PERSON.into(),
        session_ref: None,
        max_tokens: CARD_DEFAULT_TOKENS,
    };
    let warm = r.read().pending_counts(&q).expect("the warm counts");
    assert!(warm.items >= 1, "{warm:?}");
    out.push(measure_timed("wasm_pending_counts_10k", recipe.runs, |i| {
        // a new snapshot: a write in a view of its own publishes one
        write(
            &mut r,
            &format!("other{i}"),
            json!([{"op": "create", "type": "doc", "fields": {"name": format!("other-{i}"), "title": format!("Other {i}"), "doc_type": "overview"}}]),
        )
        .expect("a new snapshot");
        let st = r.read();
        let runs = module_runs_on_this_thread_for_tests();
        let s = Instant::now();
        let counts = st.pending_counts(&q).expect("the counts");
        let took = s.elapsed();
        assert_eq!(
            module_runs_on_this_thread_for_tests(),
            runs,
            "the second read runs no module"
        );
        assert_eq!(counts, warm);
        took
    }));
    // the rows the cached read's card gives are the uncached scan's
    let card: Vec<String> = r
        .read()
        .pending(&PendingQuery {
            max_tokens: rdy_engine::pending::CARD_MAX_TOKENS,
            ..q
        })
        .expect("the queue")
        .items
        .into_iter()
        .find(|i| i.r#ref == p.r#ref)
        .expect("the proposal's card")
        .facts
        .into_iter()
        .filter(|f| f.name == "Rule check")
        .map(|f| f.value)
        .collect();
    let want: Vec<String> = {
        let st = r.read();
        let scope = Scope::View("edit".into());
        let m = st.materialized(&scope).expect("the view");
        let g = st.graph(&scope).expect("its graph");
        let (empty, none) = (BTreeSet::new(), BTreeMap::new());
        let inputs = rdy_engine::filter::FilterInputs {
            pack: st.pack(),
            m: &m,
            graph: &g,
            areas: st.area_matcher(),
            suspects: &empty,
            tensions: &empty,
            coverage: &none,
        };
        rdy_engine::check::evaluate_rules(
            st.pack(),
            inputs,
            m.ids().cloned(),
            rdy_engine::check::Stage::Propose,
        )
        .expect("the uncached scan")
        .warnings
        .iter()
        .map(|w| format!("{}; fix: {}", w.message, w.fix))
        .collect()
    };
    assert_eq!(card, want, "the cached card's rows are the uncached scan's");
    assert_eq!(want.len(), recipe.claims / recipe.mark_every);
    facts.pending_rows = want.len();
    drop(r);

    // wasm_check_depth3_1k: one rule at depth 3 over claims of the perf tree, a module that
    // passes at once; the inputs that reach the cap are counted outside the timer
    let deep = parent.join("wasm-deep");
    std::fs::create_dir_all(&deep).expect("mkdir");
    let (folders, docs, claims) = recipe.tree;
    testkit::generate_tree(&deep, folders, docs, claims);
    let mut r = Rdy::open(&deep).expect("open the tree");
    land(&mut r, "work").expect("land the tree");
    drop(r);
    let mut pass = guest::pass();
    // depth 3: the module rule's depth key, after its module
    let yaml = module_pack("perf-deep", &[("deep".into(), std::mem::take(&mut pass))])
        .replace("    module: |\n", "    depth: 3\n    module: |\n");
    crate::packs::use_pack(&deep, "perf-deep", &yaml, "");
    let r = Rdy::open(&deep).expect("open the tree");
    let selected: Vec<BlockId> = {
        let m = r.read().materialized(&Scope::Canon).expect("canon");
        let mut c: Vec<BlockId> = m
            .iter()
            .filter(|b| b.block_type == "claim")
            .map(|b| b.id.clone())
            .collect();
        c.sort();
        c.truncate(recipe.deep);
        c
    };
    assert_eq!(selected.len(), recipe.deep);
    facts.deep_capped = {
        use rdy_engine::check::module_input::{ModuleState, encode_input};
        let st = r.read();
        let m = st.materialized(&Scope::Canon).expect("canon");
        let g = st.graph(&Scope::Canon).expect("graph");
        let rules = st.compiled_rules().expect("rules");
        let (name, rule) = the_module_rule(&rules);
        assert_eq!(rule.depth(), 3);
        let ms = ModuleState::new(st.pack(), &m, &g, st.area_matcher());
        selected
            .iter()
            .filter(|id| {
                let bytes = encode_input(&ms, name, rule.args(), id, 3).expect("an input");
                let tail =
                    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(300)..]).into_owned();
                !tail.contains("\"neighbours_omitted\":0,")
            })
            .count()
    };
    out.push(measure_timed("wasm_check_depth3_1k", recipe.runs, |_| {
        let (took, runs, inputs) = wasm_select_sample(&r, &Scope::Canon, &selected);
        (facts.deep_runs, facts.deep_inputs) = (runs, inputs);
        took
    }));
    assert_eq!(
        (facts.deep_runs, facts.deep_inputs),
        (recipe.deep as u64, recipe.deep)
    );
    eprintln!(
        "wasm checks: {} modules of {} bytes; {} claims, {} rule rows; depth 3: {} inputs, {} at the cap",
        recipe.modules,
        recipe.module_bytes,
        recipe.claims,
        facts.pending_rows,
        recipe.deep,
        facts.deep_capped
    );
    facts
}

// ---- vector advice and ranked search (D-5BM47, D-Y1WEY, D-76Y9H) ----

/// The four vector rows, each with a fixed p95 ceiling ([`spec_ceiling_ms`]) chosen by judgement
/// and never compared with a baseline: [`tier_vectors`] measures them in the typical workload
/// only.
pub const VECTOR_OPS: [&str; 4] = [
    "brief_vector_neighbors",
    "write_vector_neighbors",
    "search_like",
    "search_relevance",
];

/// The sizes of the vector workloads: [`VECTOR_BENCH`] on the bench, smaller ones in the tests,
/// which check counts only.
#[derive(Clone, Copy, Debug)]
struct VectorRecipe {
    /// Timed runs of each row.
    runs: usize,
    /// The corpus: docs of one section each, and the claims of each section.
    docs: usize,
    claims_per_doc: usize,
    /// The words the claims draw on, and the words of each claim.
    vocabulary: usize,
    words_per_claim: usize,
    /// The terms the corpus claims describe, one each, in turn.
    terms: usize,
    /// Every `query_every`th corpus claim starts with the relevance query word.
    query_every: usize,
}

/// The bench's recipe: 10,000 claims over 2,000 words and 50 terms; 1,000 of them hold the
/// relevance query word.
const VECTOR_BENCH: VectorRecipe = VectorRecipe {
    runs: 20,
    docs: 100,
    claims_per_doc: 100,
    vocabulary: 2000,
    words_per_claim: 6,
    terms: 50,
    query_every: 10,
};

/// The covered content blocks of the advice doc: the most a briefing scores (D-5BM47).
const VECTOR_ADVICE_SOURCES: usize = 20;

/// The created content blocks of the write row: the most a write receipt scores (D-Y1WEY).
const VECTOR_WRITE_SOURCES: usize = 10;

/// The relevance query: a word that no vocabulary word spells.
const VECTOR_QUERY: &str = "harbor";

/// What the vector workloads did, counted outside their timers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct VectorFacts {
    /// The corpus claims, outside the advice doc.
    corpus: usize,
    /// The last briefing sample: its rows, the distinct sources they are for, the distinct
    /// neighbors, and its skipped count.
    brief_rows: usize,
    brief_sources: usize,
    brief_blocks: usize,
    brief_skipped: usize,
    /// The advice doc with one more claim: its skipped count and its rows.
    wide_skipped: usize,
    wide_rows: usize,
    /// The last write sample: its rows, their distinct sources, and its skipped count.
    write_rows: usize,
    write_sources: usize,
    write_skipped: usize,
    /// The hits of the last `like` sample, and how many carry a shared link.
    like_hits: usize,
    like_linked: usize,
    /// The matched hits of the last relevance sample, and the scored entries of its page.
    relevance_total: usize,
    relevance_scored: usize,
}

/// The `k`th vocabulary word: letters only, so every one is a seed word candidate.
fn vector_word(k: usize) -> String {
    let mut w = String::from("w");
    let mut v = k;
    for _ in 0..3 {
        w.push((b'a' + (v % 26) as u8) as char);
        v /= 26;
    }
    w
}

/// A fixed stream of picks: the same recipe gives the same words.
struct Picks(u64);

impl Picks {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as usize
    }

    /// A claim body of `n` distinct vocabulary words.
    fn body(&mut self, recipe: &VectorRecipe, n: usize) -> String {
        let mut words: Vec<String> = vec![];
        while words.len() < n {
            let w = vector_word(self.next(recipe.vocabulary));
            if !words.contains(&w) {
                words.push(w);
            }
        }
        format!("{}.", words.join(" "))
    }
}

/// The vector rows ([`VECTOR_OPS`]), each with a fixed ceiling, on a project of its own under
/// `parent`, in view `vec`. The corpus is a glossary of terms and `docs` docs of claims drawn
/// from the vocabulary, each describing a term; the advice doc holds exactly
/// [`VECTOR_ADVICE_SOURCES`] claims of vocabulary words, with no link. Every read sample first
/// writes one claim to a scratch doc, outside the timer, so it reads a new snapshot whose weights
/// are built lazily from the carried counts. Setup stays outside every timer, and nothing here
/// runs a review.
fn tier_vectors(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    recipe: &VectorRecipe,
) -> VectorFacts {
    use rdy_engine::search::{SearchFilters, SearchInput};
    use rdy_engine::vector_neighbors::{AdviceCut, vector_neighbors_except};
    use rdy_engine::vectors::{VectorBudget, WeightScope};
    let mut facts = VectorFacts::default();
    let proj = parent.join("vectors");
    std::fs::create_dir_all(&proj).expect("mkdir");
    let mut r = Rdy::init(&proj, "rdy-standard").expect("init");
    let view = "vec";
    let scope = Scope::View(view.into());
    let mut picks = Picks(0x7678_7339);
    // the glossary
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$g", "fields": {"name": "glossary", "title": "Glossary", "doc_type": "overview"}}),
    ];
    for t in 0..recipe.terms {
        ops.push(json!({"op": "create", "type": "term", "id": format!("$t{t}"), "parent": "$g",
            "fields": {"name": format!("Term {}", vector_word(t))}, "body": "A term of the corpus."}));
    }
    let g = write(&mut r, view, json!(ops)).expect("the glossary");
    let terms: Vec<String> = (0..recipe.terms)
        .map(|t| g.created[&format!("$t{t}")].clone())
        .collect();
    // the corpus: each claim describes a term in turn; every `query_every`th holds the query word
    let mut linked = String::new();
    for d in 0..recipe.docs {
        let mut ops = vec![
            json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("corpus-{d}"), "title": format!("Corpus {d}"), "doc_type": "overview"}}),
            json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Claims"}}),
        ];
        for c in 0..recipe.claims_per_doc {
            let k = d * recipe.claims_per_doc + c;
            let mut body = picks.body(recipe, recipe.words_per_claim);
            if k.is_multiple_of(recipe.query_every) {
                body = format!("{VECTOR_QUERY} {body}");
            }
            ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{c}"), "parent": "$s", "body": body,
                "links": {"describes": [{"target": terms[k % recipe.terms]}]}}));
        }
        let w = write(&mut r, view, json!(ops)).expect("a corpus doc");
        if d == 0 {
            linked = w.created["$c1"].clone();
        }
        facts.corpus += recipe.claims_per_doc;
    }
    // the advice doc, its section of 20 claims, and the docs the samples write to
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$a", "fields": {"name": "advice", "title": "Advice", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$as", "parent": "$a", "fields": {"title": "Sources"}}),
        json!({"op": "create", "type": "doc", "id": "$x", "fields": {"name": "scratch", "title": "Scratch", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$xs", "parent": "$x", "fields": {"title": "Notes"}}),
        json!({"op": "create", "type": "doc", "id": "$f", "fields": {"name": "fresh", "title": "Fresh", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$fs", "parent": "$f", "fields": {"title": "Written"}}),
    ];
    for _ in 0..VECTOR_ADVICE_SOURCES {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$as", "body": picks.body(recipe, recipe.words_per_claim)}));
    }
    let w = write(&mut r, view, json!(ops)).expect("the advice doc");
    let (advice, scratch, fresh) = (
        w.created["$as"].clone(),
        w.created["$xs"].clone(),
        w.created["$fs"].clone(),
    );
    let cov = Coverage {
        ids: vec![],
        path: Some("advice".into()),
    };
    // one claim in the scratch doc: a new snapshot, outside the timer
    let touch = |r: &mut Rdy, i: usize| {
        write(
            r,
            view,
            json!([{"op": "create", "type": "claim", "parent": scratch, "body": format!("Scratch {}.", vector_word(i))}]),
        )
        .expect("a new snapshot");
    };

    let like = SearchInput::new(
        None,
        Some(linked.clone()),
        None,
        false,
        false,
        SearchFilters::default(),
    )
    .expect("the like input");
    let relevance = SearchInput::new(
        Some(VECTOR_QUERY.into()),
        None,
        None,
        false,
        false,
        SearchFilters {
            sort: Some("relevance".into()),
            ..Default::default()
        },
    )
    .expect("the relevance input");
    // setup, untimed: the view's first full build (materialized view, graph, lexicon, weights and
    // search state), so each sample reads a new snapshot that carries them, as brief_doc's do
    {
        let st = r.read();
        st.graph(&scope).expect("the graph");
        st.brief(&scope, &cov, None).expect("a first briefing");
        st.search_input(&scope, &like, None, None)
            .expect("a first like search");
        st.search_input(&scope, &relevance, None, None)
            .expect("a first relevance search");
    }

    // brief_vector_neighbors: the briefing of the advice doc, every covered source scored
    let mut sample = 0;
    out.push(measure_timed("brief_vector_neighbors", recipe.runs, |_| {
        touch(&mut r, sample);
        sample += 1;
        let st = r.read();
        let s = Instant::now();
        let b = st.brief(&scope, &cov, None).expect("the briefing");
        let took = s.elapsed();
        facts.brief_rows = b.vector_neighbors.len();
        facts.brief_sources = b
            .vector_neighbors
            .iter()
            .map(|v| v.r#for.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        facts.brief_blocks = b
            .vector_neighbors
            .iter()
            .map(|v| v.block.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        facts.brief_skipped = b.vector_neighbors_skipped;
        took
    }));

    // write_vector_neighbors: ten created claims, then the receipt's vector work on the state
    // the write produced; the write, the materialized view and its graph stay outside the timer
    out.push(measure_timed("write_vector_neighbors", recipe.runs, |_| {
        let ops: Vec<_> = (0..VECTOR_WRITE_SOURCES)
            .map(|_| json!({"op": "create", "type": "claim", "parent": fresh, "body": picks.body(recipe, recipe.words_per_claim)}))
            .collect();
        let w = write(&mut r, view, json!(ops)).expect("the created claims");
        let created: Vec<BlockId> = (0..VECTOR_WRITE_SOURCES)
            .map(|k| BlockId::parse(&w.created[&format!("op{k}")]).expect("an id"))
            .collect();
        let st = r.read();
        let m = st.materialized(&scope).expect("the view");
        let g = st.graph(&scope).expect("its graph");
        let written: BTreeSet<&BlockId> = created.iter().collect();
        let s = Instant::now();
        let weights = st
            .vector_weights(WeightScope::Read(&scope))
            .expect("the weights");
        let a = vector_neighbors_except(
            &m,
            &g,
            st.pack(),
            &weights,
            &created,
            AdviceCut::WRITE,
            &mut VectorBudget::write(),
            &|id| written.contains(id),
        );
        let took = s.elapsed();
        facts.write_rows = a.rows.len();
        facts.write_sources = a
            .rows
            .iter()
            .map(|r| &r.source)
            .collect::<BTreeSet<_>>()
            .len();
        facts.write_skipped = a.skipped;
        took
    }));

    // search_like: one corpus claim with a link, over the whole view
    out.push(measure_timed("search_like", recipe.runs, |_| {
        touch(&mut r, sample);
        sample += 1;
        let st = r.read();
        let s = Instant::now();
        let res = st
            .search_input(&scope, &like, None, None)
            .expect("like search");
        let took = s.elapsed();
        facts.like_hits = res.total;
        facts.like_linked = res
            .matches
            .iter()
            .filter(|m| m.links.as_ref().is_some_and(|l| !l.is_empty()))
            .count();
        took
    }));

    // search_relevance: the query word, every matched hit scored against the whole query
    out.push(measure_timed("search_relevance", recipe.runs, |_| {
        touch(&mut r, sample);
        sample += 1;
        let st = r.read();
        let s = Instant::now();
        let res = st
            .search_input(&scope, &relevance, None, None)
            .expect("relevance search");
        let took = s.elapsed();
        facts.relevance_total = res.total;
        facts.relevance_scored = res.matches.iter().filter(|m| m.score.is_some()).count();
        took
    }));

    // outside every timer: one more claim makes the advice doc 21 covered content blocks, and
    // its briefing scores none
    write(
        &mut r,
        view,
        json!([{"op": "create", "type": "claim", "parent": advice, "body": picks.body(recipe, recipe.words_per_claim)}]),
    )
    .expect("the twenty-first claim");
    let wide = r
        .read()
        .brief(&scope, &cov, None)
        .expect("the wide briefing");
    facts.wide_skipped = wide.vector_neighbors_skipped;
    facts.wide_rows = wide.vector_neighbors.len();
    eprintln!(
        "vectors: {} corpus claims; brief {} rows for {} sources; write {} rows for {} sources; like {} hits; relevance {} hits",
        facts.corpus,
        facts.brief_rows,
        facts.brief_sources,
        facts.write_rows,
        facts.write_sources,
        facts.like_hits,
        facts.relevance_total
    );
    facts
}

/// What [`run_workload`] keeps under its temp root between tiers: the typical project and the
/// lagging-index snapshot, which later ops reopen. The deep projects stay until the log ops
/// close them; every other entry is one tier's own fixture.
const TYPICAL_KEEP: [&str; 2] = ["p", "index.snapshot"];

/// What [`run_large_tier`] keeps under its temp root between tiers: the 50k project.
const LARGE_KEEP: [&str; 1] = ["p50"];

/// Query cap measurements live in the perf tier, never a correctness test. Build and open the
/// deterministic fan-out outside the timer; each iteration evaluates in a fresh read context.
pub const QUERY_OPS: [&str; 5] = [
    "query_step_cap",
    "query_row_cap",
    "query_top_implementers_100k",
    "query_planned_decision_keys_100k",
    "query_reference_paths_100k",
];

// The three examples shipped by the query guide, unchanged: the fixture below must make each
// nonempty, so a benchmark cannot report a fast empty-result shortcut.
const QUERY_EXAMPLES: [&str; 3] = [
    "type = decision and status = live | follow in implements | count by start.key | sort count desc | limit 10",
    "path ^= reference and planned = true | follow out decided_by as d | select path id d.id d.key d.status",
    "id = D-ZX5S6 | follow in references 1..3 | select id path depth via",
];

fn query_examples_fixture(parent: &std::path::Path, claims_per_doc: usize) -> Rdy {
    let proj = parent.join("query-questions");
    std::fs::create_dir_all(&proj).expect("questions project");
    testkit::generate_tree(&proj, 10, 10, claims_per_doc);
    let mut r = Rdy::open(&proj).expect("open questions");
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"reference","title":"Reference","doc_type":"page"}}),
        json!({"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Reference"}}),
        json!({"op":"create","type":"decision","id":"D-ZX5S6","parent":"$s","fields":{"statement":"Implement the reference.","status":"proposed"}}),
        json!({"op":"create","type":"note","parent":"$s","body":"Planned implementation.","fields":{"planned":true},"links":{"decided_by":["D-ZX5S6"]}}),
        json!({"op":"create","type":"note","parent":"$s","body":"Per {{D-ZX5S6}}."}),
    ];
    ops.extend((0..85).map(|n| json!({"op":"create","type":"note","parent":"$s","body":format!("Implementer {n}."),"links":{"implements":["D-ZX5S6"]}})));
    write(&mut r, "work", serde_json::Value::Array(ops)).expect("question examples");
    land(&mut r, "work").expect("accept example decision");
    assert_eq!(
        r.read()
            .materialized(&Scope::View("work".into()))
            .unwrap()
            .len(),
        210 + claims_per_doc * 100 + 90
    );
    r
}

fn query_measure_receipt(
    measured: &Measure,
    r: &Rdy,
    scope: &Scope,
    text: &str,
    blocks: usize,
    input_rows: Option<usize>,
) {
    let reply = r.read().query_rows(scope, text).expect("query receipt");
    eprintln!(
        "{}: blocks={blocks} input_rows={input_rows:?} output_rows={} steps={} bytes={} median_ms={} p95_ms={}",
        measured.op,
        reply.rows.len(),
        reply.steps,
        serde_json::to_vec(&reply).expect("receipt bytes").len(),
        measured.median_ms,
        measured.p95_ms
    );
}

fn query_workload(out: &mut Vec<Measure>, parent: &std::path::Path) {
    let proj = parent.join("query-perf");
    std::fs::create_dir_all(&proj).expect("query project");
    let mut r = Rdy::init(&proj, "rdy-standard").expect("query init");
    let id = |prefix: &str, n: usize| {
        format!(
            "{prefix}-{}",
            (0..5)
                .rev()
                .map(|shift| rdy_model::CROCKFORD[(n >> (shift * 5)) & 31] as char)
                .collect::<String>()
        )
    };
    let hub = id("p", 500);
    let targets: Vec<String> = (0..500).map(|n| id("p", 501 + n)).collect();
    let mut ops = vec![
        json!({"op":"create","type":"doc","id":"$d","fields":{"name":"fanout","title":"Fanout","doc_type":"page"}}),
        json!({"op":"create","type":"section","id":"$s","parent":"$d","fields":{"title":"Fanout"}}),
    ];
    ops.extend(targets.iter().map(
        |target| json!({"op":"create","type":"prose","id":target,"parent":"$s","body":"Target."}),
    ));
    ops.push(json!({"op":"create","type":"prose","id":hub,"parent":"$s","body":"Hub.","links":{"describes":targets}}));
    ops.extend((0..500).map(|n| json!({"op":"create","type":"claim","id":id("c", n),"parent":"$s","body":"Start.","links":{"describes":[hub]}})));
    let created = write(&mut r, "work", serde_json::Value::Array(ops)).expect("query fixture");
    let scope = Scope::View("work".into());
    let base = "type = claim | follow out describes | follow out describes";
    let mut sample = |op: &str, text: &str, steps: usize, rows: usize| {
        out.push(measure(op, 5, |_| {
            let reply = r.read().query_rows(&scope, text).expect("cap query");
            assert_eq!((reply.steps, reply.rows.len()), (steps, rows), "{op}");
            let bytes = serde_json::to_vec(&reply).expect("serialize all query rows");
            std::hint::black_box(bytes);
        }));
    };
    sample(QUERY_OPS[1], base, 502_003, 250_000);
    drop(sample);
    query_measure_receipt(out.last().unwrap(), &r, &scope, base, 1003, Some(500));
    // Only the bench tier constructs this 250,000-block fixture. Prose padding changes the
    // first scan but not the 500 claim starts or either follow's fan-out.
    let recipe: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/query/m5c-input-v1.json"))
            .expect("query recipe");
    let extra = recipe["perf_step_case"]["extra_prose"].as_u64().unwrap() as usize;
    let section = &created.created["$s"];
    for start in (0..extra).step_by(4000) {
        let batch = (start..(start + 4000).min(extra))
            .map(|_| json!({"op":"create","type":"prose","parent":section,"body":"Padding."}))
            .collect();
        write(&mut r, "work", serde_json::Value::Array(batch)).expect("query padding");
    }
    assert_eq!(r.read().materialized(&scope).unwrap().len(), 250_000);
    let step_query = format!("{base}{} | limit 249000 | sort id", " | sort id".repeat(11));
    out.push(measure(QUERY_OPS[0], 5, |_| {
        let reply = r
            .read()
            .query_rows(&scope, &step_query)
            .expect("step cap query");
        assert_eq!((reply.steps, reply.rows.len()), (4_000_000, 249_000));
        let bytes = serde_json::to_vec(&reply).expect("serialize all query rows");
        std::hint::black_box(bytes);
    }));
    query_measure_receipt(
        out.last().unwrap(),
        &r,
        &scope,
        &step_query,
        250_000,
        Some(500),
    );
    drop(r);
    std::fs::remove_dir_all(&proj).expect("release temporary cap fixture before 100k examples");
    let questions = query_examples_fixture(parent, 997);
    let question_scope = Scope::View("work".into());
    for (op, text) in QUERY_OPS[2..].iter().zip(QUERY_EXAMPLES) {
        out.push(measure(op, 1, |_| {
            let reply = questions
                .read()
                .query_rows(&question_scope, text)
                .expect("question query");
            assert!(!reply.rows.is_empty(), "empty question: {op}");
            std::hint::black_box(serde_json::to_vec(&reply).expect("serialize question rows"));
        }));
        query_measure_receipt(
            out.last().unwrap(),
            &questions,
            &question_scope,
            text,
            100_000,
            None,
        );
    }
}

/// Removes every entry of the workload's temp root `root` but those named in `keep`. Each tier
/// leaves its fixtures (project copies, clones, loads, dumps, built sites, projects of its own)
/// under the root by names no other tier reads, so they are removed when the tier returns,
/// outside every timer: the run's peak disk use is then the kept projects plus the largest
/// single tier, not the sum of all tiers (the 15 GB tmpfs of the nightly bench filled up).
fn sweep_scratch(root: &std::path::Path, keep: &[&str]) {
    for e in std::fs::read_dir(root).expect("read the temp root") {
        let e = e.expect("entry");
        if keep.iter().any(|k| e.file_name() == *k) {
            continue;
        }
        let p = e.path();
        if e.file_type().expect("file type").is_dir() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        }
        .unwrap_or_else(|err| panic!("remove {}: {err}", p.display()));
    }
}

pub fn run_workload() -> Vec<Measure> {
    rdy_model::seed_ids_for_tests(0x7064_6566);
    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("p");
    std::fs::create_dir_all(&proj).expect("mkdir");
    // 10 folders x 10 docs x 97 claims (+ section, doc, folder) ~ 10k blocks, in view `work`.
    let docs = testkit::generate_tree(&proj, 10, 10, 97);
    let mut r = Rdy::open(&proj).expect("open");
    land(&mut r, "work").expect("land work");
    r.tag(&approver(), "v0.1.0", None, None).expect("tag");

    // A fixed doc, its section and its first claim.
    let fx = fixture(&r, &docs);
    let section = fx.section.to_string();
    // `va` is pinned on this canon so that `propose_land_500_flat`'s landings (which rebase every
    // unpinned non-empty view, M2c reb1) leave it where the view reads have always measured it:
    // the 10k canon plus its own changes. Unpinned, it would read 2,500 landed docs more.
    r.view_create(&crate::fixtures::writer(), "va", None, true)
        .expect("pin va");
    pending_writes(&mut r, &fx.section);
    // `vr`: an unpinned view with 200 changes, which `propose_land_500_flat`'s landings rebase;
    // `tier_views` measures it, and the include and exclude ops draw on its changes. Made
    // before the snapshot below, so the lagging open still catches up the same frames.
    make_vr(&mut r, &fx, &TYPICAL_RUNS);

    // The lagging-index snapshot: made after the pending writes and before the timed writes, so
    // the later writes (and the landings) are what a cold open has to catch the index up over.
    // Outside every timer.
    r.checkpoint().expect("checkpoint");
    let index_path = r.store().dir().join("index.redb");
    drop(r);
    let snapshot = dir.path().join("index.snapshot");
    std::fs::copy(&index_path, &snapshot).expect("snapshot the index");
    let mut r = Rdy::open(&proj).expect("reopen");
    // as the daemon does after `ready`: what moved while no rdy ran is logged here, outside the
    // timer, not by the first timed write (plan M2e2)
    r.reconcile_transitions().expect("reconcile");

    let mut out = vec![];
    // built once, outside every timer, and before the heavy ops so it stays small on disk
    let mut deep = deep_history(dir.path());
    // a block 101 versions deep, in its own project: the workload project stays as it was
    let (deep_block_project, deep_claim) = deep_block(dir.path());

    out.push(measure("write_single", TYPICAL_RUNS.write, |i| {
        write(
            &mut r,
            "va",
            json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Single {i}.")}]),
        )
        .expect("write");
    }));
    out.push(measure("write_batch_200", 9, |i| {
        let ops: Vec<_> = (0..200)
            .map(|c| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Batch {i} claim {c}.")}))
            .collect();
        write(&mut r, "va", json!(ops)).expect("batch");
    }));
    out.push(measure("propose_land_500_flat", 5, |i| {
        let view = format!("flat{i}");
        let ops: Vec<_> = (0..500)
            .map(|d| json!({"op": "create", "type": "doc", "fields": {"name": format!("flat-{i}-{d}"), "title": format!("Flat {i} {d}"), "doc_type": "constraints"}}))
            .collect();
        write(&mut r, &view, json!(ops)).expect("flat write");
        // the product path only: these docs write no decision, so nothing waits for an answer
        let p = r
            .propose(&writer(), &view, &view, Some(crate::intake::TEST_SUMMARY))
            .expect("flat propose");
        r.land(&approver(), &p.id).expect("flat land");
    }));
    // no version tag on this chain, so every run walks all of its landings
    out.push(measure_timed("version_position", 20, |_| {
        cold(&mut deep, |r| {
            r.read().version_position(&Scope::Canon).expect("position")
        })
        .1
    }));
    // a cached lookup on the workload project: the first call (outside the timer) fills the cache
    r.read().version_position(&Scope::Canon).expect("warm");
    out.push(measure("version_position_cached", 200, |_| {
        r.read().version_position(&Scope::Canon).expect("position");
    }));
    // history of a 101-version block, the log's first page and the whole log: the state is
    // warmed outside each timer
    {
        let st = deep_block_project.read();
        st.materialized(&Scope::Canon).expect("warm");
        out.push(measure_timed("history_100", 20, |_| {
            let s = Instant::now();
            let h = st
                .history(&Scope::Canon, &deep_claim, DEEP_VERSIONS + 1)
                .expect("history");
            let took = s.elapsed();
            assert_eq!(h.entries.len(), DEEP_VERSIONS + 1);
            took
        }));
    }
    {
        let st = deep.read();
        st.materialized(&Scope::Canon).expect("warm");
        out.push(measure_timed("log_page_20", 20, |_| {
            let s = Instant::now();
            let rows = st.log_page(None, Some(20)).expect("log page");
            let took = s.elapsed();
            assert_eq!(rows.len(), 20);
            took
        }));
        out.push(measure_timed("log_full", 5, |_| {
            let s = Instant::now();
            let rows = st.log_rows().expect("log");
            let took = s.elapsed();
            assert_eq!(rows.len(), DEEP_LANDINGS);
            took
        }));
    }
    // no later op reads the deep projects: close them, and the next sweep removes them
    drop(deep);
    drop(deep_block_project);
    // the flat landings moved canon on, and `va` (pinned) stayed on the 10k canon
    assert_ne!(
        r.read().effective_base("va"),
        r.read().canon_head(),
        "va was rebased: the view reads would measure a different view"
    );
    tier_reads(&mut out, &mut r, &fx, "", &TYPICAL_RUNS);
    query_workload(&mut out, dir.path());
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_edit_loop(&mut out, &mut r, &fx, "", &TYPICAL_RUNS);
    tier_code(&mut out, &r, &fx, dir.path());
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_wc(&mut out, &r, dir.path());
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_render(&mut out, &r, dir.path(), "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_diff_since(&mut out, &r, "v0.1.0", 5);
    tier_site_build(&mut out, &r, "", 5);
    out.push(measure("export_import", 5, |i| {
        let export = dir.path().join(format!("export{i}"));
        r.read().export(&Scope::Canon, &export).expect("export");
        let fresh = dir.path().join(format!("fresh{i}"));
        std::fs::create_dir_all(&fresh).expect("mkdir");
        let mut r2 = Rdy::init(&fresh, "rdy-standard").expect("init");
        r2.import(&approver(), "work", &export).expect("import");
    }));
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    drop(r);
    tier_cold_open(&mut out, &proj, "", 5);
    tier_render_cold(&mut out, &proj, dir.path(), "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_dump(&mut out, &proj, dir.path(), "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_dump_chain(&mut out, &proj, dir.path(), &fx.section, &fx.claim, "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_redaction(&mut out, &proj, dir.path(), &fx.claim, "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_export(&mut out, &proj, dir.path(), 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_clone(&mut out, &proj, dir.path(), "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_publication(&mut out, &proj, dir.path(), 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_publication_costs(&mut out, &proj, dir.path(), "", 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_signatures(&mut out, &proj, dir.path(), "", SIGNATURE_RUNS);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // on projects of their own: the check ops (D-JQD5X), reported
    tier_checks(&mut out, dir.path(), &TYPICAL_RUNS);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // on projects of their own: the check-module rows (D-QVTJ9), each with a fixed ceiling
    tier_wasm_checks(&mut out, dir.path(), &WASM_BENCH);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // on a project of its own: the vector rows (D-5BM47, D-Y1WEY, D-76Y9H), each with a fixed
    // ceiling
    tier_vectors(&mut out, dir.path(), &VECTOR_BENCH);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_change_plan(&mut out, &proj, dir.path(), "", &TYPICAL_RUNS, 5, PLAN_N);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // Cold open with a lagging index: the project is closed, so put the old index back over the
    // current one (outside the timer); open then catches it up from the log.
    let mut lag = None;
    out.push(measure_timed("cold_open_lagging", 5, |_| {
        std::fs::copy(&snapshot, &index_path).expect("restore the lagging index");
        let s = Instant::now();
        let r = Rdy::open(&proj).expect("open");
        r.read().materialized(&Scope::Canon).expect("canon");
        let took = s.elapsed();
        lag.get_or_insert(r.store().open_report().caught_up_frames);
        took
    }));
    eprintln!(
        "cold_open_lagging: caught up {} frames",
        lag.expect("ran at least once")
    );
    // the in-process comparator for `daemon_write_single`: one `new_doc` (a doc and its
    // skeleton). After the cold opens, so they open the same project as before the daemon ops
    // were added (before them, its 30 docs in `vd` gave the lagging open 271 more frames to
    // catch up: 4,822 instead of 4,551)
    let mut r = Rdy::open(&proj).expect("open");
    // as the daemon does after `ready`: what moved while no rdy ran is logged here, outside the
    // timer, not by the first timed write (plan M2e2)
    r.reconcile_transitions().expect("reconcile");
    out.push(measure("new_doc_single", 30, |i| {
        r.new_doc(&writer(), "vd", &format!("nd-{i}"), None, None)
            .expect("new_doc");
    }));
    drop(r);
    out.extend(daemon_ops(&proj, ""));
    out.extend(daemon_mcp_on_copy(&proj, dir.path()));
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    out.extend(site_ops(&proj, dir.path(), &docs, &fx, "", &TYPICAL_RUNS));
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_site_profiles(&mut out, &proj, dir.path(), &fx, "", 5, &TYPICAL_RUNS);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    out.extend(daemon_clients_ops(&proj, dir.path(), TYPICAL_RUNS.write));
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    out.extend(bound_ops(dir.path()));
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    out.extend(stdio_mcp_ops(dir.path()));
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // the view ops last: the views and landings they leave behind would move the ops above
    let mut r = Rdy::open(&proj).expect("open");
    // as the daemon does after `ready`: what moved while no rdy ran is logged here, outside the
    // timer, not by the first timed write (plan M2e2)
    r.reconcile_transitions().expect("reconcile");
    tier_views(&mut out, &mut r, &fx, "", &TYPICAL_RUNS);
    tier_intake(&mut out, &mut r, "", TYPICAL_RUNS.view_ops);
    tier_versions_page(&mut out, &mut r, "vb", 5);
    tier_invariants(&mut out, &r, TYPICAL_RUNS.read);
    // after the view ops (the view it leaves behind would move the ops before it), before the
    // in-flight ops (which close it and add 1k in-flight changes)
    tier_entities(&mut out, &mut r, &fx, "", &TYPICAL_RUNS);
    tier_inflight(&mut out, &mut r, &fx, "", &TYPICAL_RUNS, INFLIGHT_N);
    tier_tensions(
        &mut out,
        &mut r,
        &fx,
        "",
        &TYPICAL_RUNS,
        INFLIGHT_N,
        TENSION_CITING,
    );
    tier_reviews(&mut out, &mut r, "", &TYPICAL_RUNS, SPARSE_AREA);
    tier_inbox(&mut out, &mut r, &fx, "", &TYPICAL_RUNS, 200);
    drop(r);
    // on projects of their own: the records they add move nothing above
    tier_coord(&mut out, dir.path(), "", &TYPICAL_RUNS, COORD_N);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_m3a(&mut out, dir.path(), "", TYPICAL_RUNS.landing, &M3A_TYPICAL);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_m3(&mut out, dir.path(), M3_RUNS);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    tier_snapshot_delta(&mut out, dir.path());
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // on a project of its own
    tier_render_dense(&mut out, dir.path(), "", 1, 5);
    sweep_scratch(dir.path(), &TYPICAL_KEEP);
    // the large `rdy_write` last, on a reopened project: its 6,000 blocks move nothing above
    tier_mcp(&mut out, &proj);
    // nothing below reads the typical project or its index snapshot
    sweep_scratch(dir.path(), &[]);
    if crate::fixtures::deep() {
        out.extend(run_large_tier(dir.path()));
    }
    rdy_model::unseed_ids_for_tests();
    out
}

/// The SD1 rows (D-RP6SM, D-918YB; D-ANNKF), each with a fixed p95 ceiling
/// ([`spec_ceiling_ms`]) and never compared with a baseline: [`tier_snapshot_delta`] measures
/// the first three in the typical workload, [`sd1_upgrade_large`] the last in the large tier (`RDY_QA_DEEP=1`).
pub const SD1_OPS: [&str; 4] = [
    "snapshot_delta_read_cold",
    "snapshot_delta_read_warm",
    "snapshot_delta_land",
    "snapshot_delta_upgrade_large",
];

/// The view the SD1 land fixture writes in.
const SD1_VIEW: &str = "sdl";

/// `snapshot_delta_read_cold` and `snapshot_delta_read_warm`: the head landing's map of a history
/// of [`crate::snapshot_delta_fixture::PERF_READ`] (10,000 blocks, 1,000 deltas, ten set entries
/// per non-root delta), read through the store's own map read. The history is made in memory and
/// written as one batch, outside every timer. Cold: the map cache is emptied before each run, so
/// the fold of all 1,000 deltas and the returned map are timed. Warm: the cache holds the map, and
/// the returned map is timed. Each run's map is checked outside the timer against the recipe's
/// own final map.
fn sd1_reads(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    runs: usize,
    recipe: crate::snapshot_delta_fixture::Recipe,
) {
    use crate::snapshot_delta_fixture as fx;
    let dir = parent.join("sdl-read");
    let hist = recipe.build();
    assert_eq!(hist.deltas.len(), recipe.landings);
    let store = fx::source_store(&dir, &hist);
    let reader = store.reader();
    let head = *hist.landings.last().expect("a landing");
    let state = *hist.states.last().expect("a state");
    out.push(measure_timed("snapshot_delta_read_cold", runs, |_| {
        reader.clear_map_cache_for_tests();
        let s = Instant::now();
        let map = reader.snapshot_at(&head).expect("the head map");
        let took = s.elapsed();
        assert_eq!(map.blocks.len(), recipe.blocks);
        assert_eq!(map.id(), state, "the folded map is the landing's full map");
        took
    }));
    // populate the cache, then measure what a read of a cached map costs
    let warm = reader.snapshot_at(&head).expect("populate the cache");
    assert!(warm.blocks == hist.final_map, "the recipe's own final map");
    out.push(measure_timed("snapshot_delta_read_warm", runs, |_| {
        let s = Instant::now();
        let map = reader.snapshot_at(&head).expect("the head map");
        let took = s.elapsed();
        assert_eq!(map.blocks.len(), recipe.blocks);
        took
    }));
    drop(reader);
    drop(store);
    std::fs::remove_dir_all(&dir).expect("remove the read fixture");
}

/// `snapshot_delta_land`: the landing of a proposal that sets ten blocks and drops two, onto a
/// current map of at least [`crate::snapshot_delta_fixture::PERF_LAND_BLOCKS`] blocks (the typical
/// tier's tree shape: 10 folders of 10 docs of 98 claims, 10,010 blocks). The write and the proposal are made once, outside every timer; each run
/// copies the project, opens it and times `Rdy::land` alone: the prepared landing, its append and
/// the durable acknowledgement. The landing's delta is checked outside the timer: ten sets and two
/// drops, based on the previous landing's delta.
fn sd1_land(out: &mut Vec<Measure>, parent: &std::path::Path, runs: usize) {
    use crate::snapshot_delta_fixture as fx;
    // 10 folders x 10 docs x 98 claims (+ section, doc, folder) = 10,010 blocks, landed
    let fixture = parent.join("sdl-land");
    std::fs::create_dir_all(&fixture).expect("mkdir");
    let docs = testkit::generate_tree(&fixture, 10, 10, 98);
    let (proposal, changes) = {
        let mut r = Rdy::open(&fixture).expect("open the land fixture");
        land(&mut r, "work").expect("land the base");
        let canon = r.read().materialized(&Scope::Canon).expect("canon");
        assert!(
            canon.len() >= fx::PERF_LAND_BLOCKS,
            "{} blocks",
            canon.len()
        );
        // the first claim of each of the first twelve docs: ten are edited, two are deleted
        let claims: Vec<BlockId> = docs[..fx::PERF_LAND_SETS + fx::PERF_LAND_DROPS]
            .iter()
            .map(|path| {
                let doc = r.read().resolve_path(&Scope::Canon, path).expect("doc");
                let section = canon.children(Some(&doc))[0].id.clone();
                canon.children(Some(&section))[0].id.clone()
            })
            .collect();
        drop(canon);
        let mut ops: Vec<serde_json::Value> = claims[..fx::PERF_LAND_SETS]
            .iter()
            .map(|c| json!({"op": "update", "id": c.to_string(), "body": "Edited by the land fixture."}))
            .collect();
        ops.extend(
            claims[fx::PERF_LAND_SETS..]
                .iter()
                .map(|c| json!({"op": "delete", "id": c.to_string()})),
        );
        write(&mut r, SD1_VIEW, serde_json::Value::Array(ops)).expect("the land write");
        // the open items of the change plan are answered before the propose binds the plan
        crate::intake::answer_open_items(&mut r, &writer(), SD1_VIEW);
        let p = r
            .propose(
                &writer(),
                SD1_VIEW,
                SD1_VIEW,
                Some(crate::intake::TEST_SUMMARY),
            )
            .expect("propose the view");
        crate::intake::confirm_before_landing(&mut r, &approver(), &p);
        r.close().expect("close the fixture");
        (p.id.clone(), p.changes)
    };
    assert!(changes >= 1, "the proposal carries its change");
    out.push(measure_timed("snapshot_delta_land", runs, |i| {
        let work = parent.join(format!("sdl-land-run{i}"));
        copy_project(&fixture, &work);
        let mut r = Rdy::open(&work).expect("open the copy");
        r.reconcile_transitions().expect("reconcile");
        let s = Instant::now();
        r.land(&approver(), &proposal).expect("land the view");
        let took = s.elapsed();
        // the new head's delta: ten sets and two drops (the claims' parent section and doc keep
        // their versions), on the previous landing's delta
        let reader = r.store().reader();
        let head = reader.canon_head().expect("canon").expect("a head");
        let (d, _) = reader
            .snapshot_delta_of(&head)
            .expect("the delta index")
            .expect("the landing's delta");
        let delta: rdy_model::SnapshotDelta = r
            .store()
            .get_typed(rdy_store::kinds::SNAPSHOT_DELTA, &d)
            .expect("the delta");
        assert_eq!(delta.set.len(), fx::PERF_LAND_SETS, "ten sets");
        assert_eq!(delta.drop.len(), fx::PERF_LAND_DROPS, "two drops");
        assert!(
            delta.base.is_some(),
            "based on the previous landing's delta"
        );
        drop(reader);
        drop(r);
        std::fs::remove_dir_all(&work).expect("remove the copy");
        took
    }));
    std::fs::remove_dir_all(&fixture).expect("remove the fixture");
}

/// `snapshot_delta_upgrade_large`: the writer's open of a legacy project of
/// [`crate::snapshot_delta_fixture::PERF_UPGRADE`] (10,000 landings, each with a SNAPSHOT of
/// 10,000 entries; one changed entry per later landing). Each run streams the legacy project into
/// a pristine directory of its own outside the timer (gigabytes of SNAPSHOTs,
/// `write_legacy_streamed`), and times `maintenance::run`: the backup copy, the append of 10,000
/// deltas, the reindex, the full check and the mirrors. No source copy is kept beside the run:
/// the project and the upgrade's own backup copy are about 4 GB each, and a third copy would
/// put this op alone over 12 GB of the nightly bench's 15 GB /tmp. After each run, outside the
/// timer, every landing's `state` and delta and the final map are verified, and the run's
/// directory is removed.
fn sd1_upgrade_large(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    runs: usize,
    recipe: crate::snapshot_delta_fixture::Recipe,
) {
    use crate::snapshot_delta_fixture as fx;
    out.push(measure_timed("snapshot_delta_upgrade_large", runs, |i| {
        let work = parent.join(format!("sdl-upgrade-run{i}"));
        let facts = fx::legacy_project(&work, recipe, 50);
        assert_eq!(facts.landings.len(), recipe.landings);
        let s = Instant::now();
        let report = rdy_engine::maintenance::run(&work, false).expect("the upgrade");
        let took = s.elapsed();
        assert!(
            report.changed && report.reindexed && report.checked,
            "{report:?}"
        );
        assert_eq!(
            report.steps,
            ["snapshot_delta".to_string(), "dedup-spans-1".to_string()]
        );
        assert!(report.backup.is_some() && report.batch.is_some());
        // every hash, after the measured upgrade
        let r = Rdy::open(&work).expect("open the upgraded copy");
        let reader = r.store().reader();
        for (n, l) in facts.landings.iter().enumerate() {
            let rec = reader.landing(l).expect("the landing");
            assert_eq!(rec.state, facts.states[n], "landing {n}: its full hash");
            assert!(
                reader.snapshot_delta_of(l).expect("index").is_some(),
                "landing {n}"
            );
        }
        let last = facts.landings.last().expect("a landing");
        let tip = reader.snapshot_at(last).expect("the last map");
        assert!(tip.blocks == facts.final_map, "the final map");
        drop(reader);
        drop(r);
        std::fs::remove_dir_all(&work).expect("remove the upgraded project");
        took
    }));
}

/// The three SD1 rows of the typical workload ([`SD1_OPS`] but the upgrade): each on a project or
/// store of its own under `parent`, so they move nothing the other tiers measure.
fn tier_snapshot_delta(out: &mut Vec<Measure>, parent: &std::path::Path) {
    sd1_reads(
        out,
        parent,
        TYPICAL_RUNS.read,
        crate::snapshot_delta_fixture::PERF_READ,
    );
    sd1_land(out, parent, TYPICAL_RUNS.landing);
}

/// The five M3 rows (M3 gate, D-PACK3), in the order [`tier_m3`] measures them. All are reported
/// with no ceiling.
pub const M3_OPS: [&str; 5] = [
    "m3_readiness",
    "m3_answer_relay",
    "m3_policy_land",
    "m3_compact",
    "publication_check",
];

/// Runs of each M3 row in the typical workload.
const M3_RUNS: usize = 5;
/// Claims of the stable change `m3_readiness` proposes.
pub const M3_CLAIMS: usize = 40;
/// Docs the profile of `publication_check` selects.
pub const M3_SELECTED_DOCS: usize = 20;
/// Bytes of the blob `m3_compact`'s copy has removed.
pub const M3_BLOB_BYTES: usize = 64 * 1024;

/// What the M3 rows produced, summed over their runs; [`tier_m3`] prints it beside the timings.
/// The byte counts are those of the first compaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct M3Facts {
    /// Claims of each proposed stable change.
    pub claims: usize,
    /// Proposals that stored an assessment.
    pub assessments: usize,
    /// Approve cards the queue showed for them.
    pub cards: usize,
    /// Relayed approvals that landed.
    pub relayed_landings: usize,
    /// Agent landings the policy accepted.
    pub policy_landings: usize,
    /// Compactions that reported the removed blob.
    pub compactions: usize,
    /// Publication checks run.
    pub checks: usize,
    /// Docs the checked profile selects.
    pub selected_docs: usize,
    /// Visible references the check found leaving the selection.
    pub visible_refs: usize,
    /// Link edges the check found leaving the selection.
    pub links_outside: usize,
    /// The compacted log's logical, removed, punched and allocated bytes.
    pub logical_bytes: u64,
    pub removed_bytes: u64,
    pub punched_bytes: u64,
    pub allocated_bytes: u64,
}

/// The person every M3 approval names.
const M3_PERSON: &str = crate::intake::PERSON;

/// `m3_readiness` and `m3_answer_relay`: in a project of their own, `runs` docs, each with a
/// stable section landed. For each run, a view writes [`M3_CLAIMS`] claims under its doc's section,
/// briefed, outside the timer; `m3_readiness` times its propose, which checks readiness and stores
/// the assessment and card. Then, for each version, the queue's approve card is read outside the
/// timer and `m3_answer_relay` times the relayed approval through `Rdy::answer`, with its durable
/// landing. Each version writes its own doc, so no landing moves another's reach.
fn m3_readiness_and_relay(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    runs: usize,
    facts: &mut M3Facts,
) {
    use crate::edit_loop::{brief_of, write_cited};
    let dir = parent.join("m3-ready");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut r = Rdy::init(&dir, "rdy-standard").expect("init");
    let mut sections = vec![];
    for i in 0..runs {
        let w = write(
            &mut r,
            "m3-seed",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": format!("m3-doc-{i}"), "title": format!("M3 doc {i}"), "doc_type": "overview"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
            ]),
        )
        .expect("seed doc");
        sections.push(BlockId::parse(&w.created["$s"]).expect("section id"));
    }
    land(&mut r, "m3-seed").expect("land the seed");
    let t = brief_of(&r, &Scope::Canon, &sections.iter().collect::<Vec<_>>())
        .base
        .token;
    let ops: Vec<_> = sections
        .iter()
        .map(|s| json!({"op": "update", "id": s.to_string(), "fields": {"lifecycle": "stable"}}))
        .collect();
    write_cited(&mut r, "m3-stable", json!(ops), Some(&t)).expect("make the sections stable");
    // the decision every stable change implements: stable content needs a justification
    let d = r
        .decide(
            &writer(),
            "m3-stable",
            DecisionInput {
                parent: String::new(),
                statement: "The rules grow by one claim per need".into(),
                reversibility: Some("two_way".into()),
                ..Default::default()
            },
        )
        .expect("decide");
    let decision = BlockId::parse(&d.created["$decision"]).expect("decision id");
    land(&mut r, "m3-stable").expect("land the stable sections");

    let mut versions = vec![];
    out.push(measure_timed("m3_readiness", runs, |i| {
        let view = format!("m3r{i}");
        let section = &sections[i];
        let scope = Scope::View(view.clone());
        let t = brief_of(&r, &scope, &[section]).base.token;
        let ops: Vec<_> = (0..M3_CLAIMS)
            .map(|c| json!({"op": "create", "type": "claim", "parent": section.to_string(), "body": format!("Stable claim {c} of run {i}.")}))
            .collect();
        r.write_briefed(
            &writer(),
            WriteRequest {
                view: view.clone(),
                ops: crate::fixtures::parse_test_ops(json!(ops)).expect("the claims' ops"),
                justification: Some(Justification::Implements(vec![decision.clone()])),
                message: String::new(),
            },
            Some(t),
        )
        .expect("write the stable change");
        crate::intake::answer_open_items(&mut r, &writer(), &view);
        let s = Instant::now();
        let p = r
            .propose(&writer(), &view, &view, Some("Adds forty stable claims."))
            .expect("propose the stable change");
        let took = s.elapsed();
        assert!(p.ready, "the stable change is ready: {:#?}", p.issues);
        versions.push(p);
        took
    }));
    for p in &versions {
        let st = r.read();
        let v: Hash = p.id.parse().expect("version hash");
        let stored = st
            .reader()
            .assessment_of_proposal(&v, st.seq())
            .expect("assessment lookup");
        assert!(stored.is_some(), "{} stores an assessment", p.r#ref);
        facts.assessments += 1;
    }
    facts.claims = M3_CLAIMS;
    let query = PendingQuery {
        person: M3_PERSON.into(),
        session_ref: None,
        max_tokens: CARD_DEFAULT_TOKENS,
    };
    let relay = RelayInput {
        evidence: Some("Yes, land it.".into()),
        question: Some("Shall I record your answer?".into()),
        session_ref: Some("perf-m3".into()),
        ..Default::default()
    };
    let agent = Session::agent("agent:relay".into(), Some("perf".into()), Role::Writer)
        .expect("agent session");
    out.push(measure_timed("m3_answer_relay", runs, |i| {
        let p = &versions[i];
        let card = r
            .read()
            .pending(&query)
            .expect("pending")
            .items
            .into_iter()
            .find(|it| it.r#ref == p.r#ref && it.kind == ItemKind::Approve)
            .unwrap_or_else(|| panic!("an approve card for {}", p.r#ref));
        facts.cards += 1;
        let req = AnswerRequest {
            r#ref: card.r#ref.clone(),
            option: "approve".into(),
            card_hash: Some(card.card_hash.clone()),
            relay: relay.clone(),
            ..Default::default()
        };
        let s = Instant::now();
        let info = r
            .answer(&agent, M3_PERSON, req)
            .expect("relay the approval");
        let took = s.elapsed();
        let landing = info.landing.expect("the approval landed");
        assert_eq!(landing.assurance, "relayed");
        facts.relayed_landings += 1;
        took
    }));
    drop(r);
    std::fs::remove_dir_all(&dir).expect("remove the readiness project");
}

/// `m3_policy_land`: in an `rdy-qa` pack project of its own, a draft doc with `runs` claims and an
/// authority policy whose one whole-version rule lets agents `agent:a*` land editorial draft
/// edits. For each run, agent `agent:a<i>` fixes a typo in claim `i` and proposes it, outside the
/// timer; the timer covers `Rdy::land_by_policy`, its durable landing included.
fn m3_policy_land(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    runs: usize,
    facts: &mut M3Facts,
) {
    use crate::tensions::{ag, j_typo, put_j, upd};
    let dir = parent.join("m3-policy");
    std::fs::create_dir_all(&dir).expect("mkdir");
    drop(Rdy::init(&dir, "rdy-standard").expect("init"));
    std::fs::write(
        dir.join(".rdy/packs/rdy-qa.yaml"),
        crate::packs::QA_PACK_YAML,
    )
    .expect("pack");
    std::fs::write(dir.join(".rdy.yaml"), "pack: rdy-qa\n").expect("config");
    let mut r = Rdy::open(&dir).expect("open");
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$s", "parent": "$n", "fields": {"title": "Ideas"}}),
    ];
    for i in 0..runs {
        ops.push(json!({"op": "create", "type": "claim", "id": format!("$c{i}"), "parent": "$s", "body": format!("Claim {i} holds.")}));
    }
    let w = write(&mut r, "seed", json!(ops)).expect("seed");
    let claims: Vec<BlockId> = (0..runs)
        .map(|i| BlockId::parse(&w.created[&format!("$c{i}")]).expect("claim id"))
        .collect();
    land(&mut r, "seed").expect("land the seed");
    let w = write(
        &mut r,
        "pol",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "rules", "title": "Rules", "doc_type": "overview"}},
            {"op": "create", "type": "decision", "id": "$dec", "parent": "$d", "fields": {"statement": "Adopt the policy", "status": "proposed", "needs_content": false}}
        ]),
    )
    .expect("the rules doc");
    let (doc, decision) = (w.created["$d"].clone(), w.created["$dec"].clone());
    let policy = json!({
        "key": "authority-policy",
        "agent_may_accept": [{
            "name": "drafts",
            "actors": ["agent:a*"],
            "lifecycle": "draft",
            "justifications": ["implements", "editorial"],
            "decisions": "none",
            "max_blocks": 20,
            "max_items": 20
        }],
        "roles": {"approvers": [M3_PERSON]},
        "require": [{"when": "decision", "role": "approvers"}],
        "owners": []
    });
    r.write(
        &writer(),
        rdy_engine::WriteRequest {
            view: "pol".into(),
            ops: crate::fixtures::parse_test_ops(json!([
                {"op": "create", "type": "authority_policy", "parent": doc, "fields": policy}
            ]))
            .expect("the policy ops"),
            justification: Some(rdy_model::Justification::Implements(vec![
                BlockId::parse(&decision).expect("decision id"),
            ])),
            message: String::new(),
        },
    )
    .expect("write the policy");
    land(&mut r, "pol").expect("land the policy");

    out.push(measure_timed("m3_policy_land", runs, |i| {
        let name = format!("a{i}");
        put_j(
            &mut r,
            &name,
            upd(&claims[i], &format!("Claim {i} holds, now.")),
            j_typo(),
        );
        let agent = ag(&name);
        let p = r
            .propose(&agent, &name, &name, Some("Fixes a typo."))
            .expect("propose the typo fix");
        assert!(p.ready, "{name}: {:#?}", p.issues);
        let s = Instant::now();
        let info = r.land_by_policy(&agent, &p.r#ref).expect("land by policy");
        let took = s.elapsed();
        assert_eq!(info.assurance, "policy");
        facts.policy_landings += 1;
        took
    }));
    drop(r);
    std::fs::remove_dir_all(&dir).expect("remove the policy project");
}

/// `m3_compact`: a project whose figure and its 64 KiB blob were removed by one approved removal,
/// closed; each run compacts a fresh copy of it, the copy made and opened outside the timer and
/// removed after it. The first run's logical, removed, punched and allocated bytes and its notes are
/// printed; a punch the file system does not support is a note, not a failure.
fn m3_compact(out: &mut Vec<Measure>, parent: &std::path::Path, runs: usize, facts: &mut M3Facts) {
    let src = parent.join("m3-compact");
    std::fs::create_dir_all(&src).expect("mkdir");
    let mut r = Rdy::init(&src, "rdy-standard").expect("init");
    // distinct bytes, so no chunk is shared with another
    let mut x: u32 = 0x6d33_c0de;
    let bytes: Vec<u8> = (0..M3_BLOB_BYTES)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect();
    let blob = r.store_mut().put_blob(&bytes).expect("put the blob");
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "gallery", "title": "Gallery", "doc_type": "page"}},
            {"op": "create", "type": "prose", "parent": "$d", "body": "This prose stays."},
            {"op": "create", "type": "figure", "id": "$f", "parent": "$d", "fields": {"blob": blob.to_string(), "media_type": "image/png", "alt": "A figure"}}
        ]),
    )
    .expect("write the figure");
    let figure = BlockId::parse(&w.created["$f"]).expect("figure id");
    land(&mut r, "work").expect("land the figure");
    // one approved removal of the figure and its blob, through its durable completion
    let input = rdy_engine::redaction::RedactInput {
        targets: vec![figure.to_string(), format!("blob:{blob}")],
        reason_class: "secret".to_string(),
        reason: "perf: remove one blob".to_string(),
        dry_run: false,
    };
    r.redact_in(&writer(), "redact", input)
        .expect("record the request");
    let prop = r
        .propose(
            &writer(),
            "redact",
            "Remove one figure",
            Some(crate::intake::TEST_SUMMARY),
        )
        .expect("propose");
    r.land(&approver(), &prop.id).expect("land the removal");
    r.close().expect("close");

    out.push(measure_timed("m3_compact", runs, |i| {
        let work = parent.join(format!("m3-compact-{i}"));
        copy_project(&src, &work);
        let r = Rdy::open(&work).expect("open the copy");
        let s = Instant::now();
        let report = r.compact(false).expect("compact");
        let took = s.elapsed();
        assert!(
            report.removed_bytes >= M3_BLOB_BYTES as u64,
            "the removed blob: {report:?}"
        );
        if i == 0 {
            eprintln!(
                "m3_compact: logical {} bytes, removed {}, punched {}, allocated {}; notes {:?}",
                report.log_bytes,
                report.removed_bytes,
                report.punched_bytes,
                report.on_disk_bytes,
                report.notes
            );
            facts.logical_bytes = report.log_bytes;
            facts.removed_bytes = report.removed_bytes;
            facts.punched_bytes = report.punched_bytes;
            facts.allocated_bytes = report.on_disk_bytes;
        }
        facts.compactions += 1;
        drop(r);
        std::fs::remove_dir_all(&work).expect("remove the copy");
        took
    }));
    std::fs::remove_dir_all(&src).expect("remove the compaction project");
}

/// `publication_check`: a public profile of [`M3_SELECTED_DOCS`] docs. Each selected doc's claim
/// has a visible reference to a claim outside the selection and a hidden `decided_by` link to a
/// decision outside it. The timer covers `publication::check` on a warm state.
fn m3_publication_check(
    out: &mut Vec<Measure>,
    parent: &std::path::Path,
    runs: usize,
    facts: &mut M3Facts,
) {
    let dir = parent.join("m3-pubcheck");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut r = Rdy::init(&dir, "rdy-standard").expect("init");
    let w = write(
        &mut r,
        "out",
        json!([
            {"op": "create", "type": "doc", "id": "$out", "fields": {"name": "out", "title": "Out", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$os", "parent": "$out", "fields": {"title": "Rulings"}},
            // shipped, so the public profile keeps the claims it governs (D-WJ0SJ: a new decision
            // defaults to `built: planned`, and a public profile hides what it governs)
            {"op": "create", "type": "decision", "id": "$d", "parent": "$os", "fields": {"statement": "The ruling.", "status": "proposed", "built": "1.0.0"}},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$os", "body": "The outside claim."},
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}}
        ]),
    )
    .expect("the outside doc");
    let (decision, outside, admin) = (
        w.created["$d"].clone(),
        w.created["$c"].clone(),
        w.created["$admin"].clone(),
    );
    let mut ops = vec![];
    for i in 0..M3_SELECTED_DOCS {
        ops.push(json!({"op": "create", "type": "doc", "id": format!("$p{i}"), "fields": {"name": format!("pub-{i}"), "title": format!("Public {i}"), "doc_type": "page"}}));
        ops.push(json!({"op": "create", "type": "section", "id": format!("$s{i}"), "parent": format!("$p{i}"), "fields": {"title": "Notes"}}));
        ops.push(
            json!({"op": "create", "type": "claim", "parent": format!("$s{i}"),
            "body": format!("Public claim {i} builds on {{{{{outside}}}}}."),
            "links": {"decided_by": [{"target": decision}]}}),
        );
    }
    let w = write(&mut r, "out", json!(ops)).expect("the selected docs");
    let select: Vec<String> = (0..M3_SELECTED_DOCS)
        .map(|i| w.created[&format!("$p{i}")].clone())
        .collect();
    write(
        &mut r,
        "out",
        json!([{"op": "create", "type": "publication_profile", "parent": admin,
            "fields": {"key": "m3-open", "title": "Open", "audience": "public", "select": select}}]),
    )
    .expect("the profile");
    land(&mut r, "out").expect("land the publication fixture");
    let st = r.read();
    st.materialized(&Scope::Canon).expect("warm");
    out.push(measure_timed("publication_check", runs, |_| {
        let s = Instant::now();
        let v = rdy_engine::publication::check(&st, "m3-open", None, None, None).expect("check");
        let took = s.elapsed();
        let refs = &v["references"];
        let count = |x: &serde_json::Value| x.as_u64().expect("a count") as usize;
        facts.selected_docs = count(&v["selection"]["docs"]);
        facts.visible_refs = count(&refs["total"]);
        facts.links_outside = count(&refs["links_outside"]["count"]);
        facts.checks += 1;
        took
    }));
    drop(st);
    drop(r);
    std::fs::remove_dir_all(&dir).expect("remove the publication project");
}

/// The five M3 rows ([`M3_OPS`]), each on a fixed small project of its own under `parent`, each
/// fixture prepared outside the timer. Returns what the rows produced (printed too). Typical tier
/// only: the fixtures are fixed, not scaled.
fn tier_m3(out: &mut Vec<Measure>, parent: &std::path::Path, runs: usize) -> M3Facts {
    let mut facts = M3Facts::default();
    m3_readiness_and_relay(out, parent, runs, &mut facts);
    m3_policy_land(out, parent, runs, &mut facts);
    m3_compact(out, parent, runs, &mut facts);
    m3_publication_check(out, parent, runs, &mut facts);
    eprintln!("m3: {facts:?}");
    facts
}

/// `invariants_check_all` (typical tier): the checker over canon and every open view, from one
/// snapshot, then `fsck` and the `logged` rule (D-XH24M). Run after the view ops, so the views
/// they leave behind are checked. A violation is printed, not asserted: the op times the checker.
fn tier_invariants(out: &mut Vec<Measure>, r: &Rdy, runs: usize) {
    let mut violations = 0usize;
    out.push(measure("invariants_check_all", runs, |_| {
        violations = crate::invariants::check_all(r).err().map_or(0, |v| v.len());
    }));
    if violations > 0 {
        eprintln!("invariants_check_all: {violations} violations on the workload");
    }
}

/// Starts a daemon over `proj` (idle timeout 60 s, human actor `human:qa`, the fixture writer).
fn daemon_start(proj: &std::path::Path) -> ServeRun {
    daemon_start_idle(proj, Some(Duration::from_secs(60)))
}

/// [`daemon_start`] with the idle timeout `idle`.
fn daemon_start_idle(proj: &std::path::Path, idle: Option<Duration>) -> ServeRun {
    rdy_daemon::start(ServeOptions {
        project: proj.to_path_buf(),
        version: "perf".into(),
        detach: false,
        idle_timeout: idle,
        human_actor: Some("human:qa".into()),
        site_lan_override: None,
    })
    .unwrap_or_else(|e| panic!("start the daemon: {e}"))
}

/// A daemon for the site ops, held up for as long as the hold lives. The ops keep no socket
/// open, and in-process streams and writes are not keepers, so without the hold the idle timer
/// would run from `ready` and close the site and the writer under a long run.
fn site_daemon_start(proj: &std::path::Path, idle: Duration) -> (ServeRun, IdleHold) {
    let run = daemon_start_idle(proj, Some(idle));
    let hold = run.handle().hold();
    (run, hold)
}

/// A `ctl` connection to the daemon at `proj`, past `ready` (waits for it while it is `starting`).
async fn daemon_ready(proj: &std::path::Path) -> Client {
    let hello = Hello {
        mcp_tools: None,
        rdy: PROTO_VERSION,
        version: "perf".into(),
        build: rdy_daemon::BUILD.to_string(),
        proto: Proto::Ctl,
        cwd: proj.to_path_buf(),
        project: rdy_daemon::RunDir::of_project(std::path::Path::new(&proj))
            .project_id()
            .expect("the project's .rdy"),
    };
    let run = RunDir::of_project(proj);
    match rdy_daemon::connect(&run, &hello).await {
        Attempt::Ready(c) => c,
        Attempt::Starting(p) => p
            .wait(Instant::now() + Duration::from_secs(30), &mut |_| {})
            .await
            .unwrap_or_else(|e| panic!("the daemon did not become ready: {e}")),
        other => panic!("the daemon did not answer the hello: {other:?}"),
    }
}

fn daemon_stop(run: ServeRun) {
    run.handle().stop();
    run.wait()
        .unwrap_or_else(|e| panic!("the daemon failed: {e}"));
}

/// The daemon ops, on the typical project once every in-process handle on it is closed:
/// `daemon_write_single` (one `new_doc` over a `ctl` connection, the same shape as
/// `new_doc_single`) and `daemon_cold_start` (start to `ready` on a project whose index is
/// current: the warm-up plus the bind, not a catch-up). `sfx` names the tier (`""` or `_50k`).
fn daemon_ops(proj: &std::path::Path, sfx: &str) -> Vec<Measure> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime");
    let mut out = vec![];
    let run = daemon_start(proj);
    let mut c = rt.block_on(daemon_ready(proj));
    // the human session, who may write into `va`
    rt.block_on(c.ctl("session", json!({"actor": null, "run": null})))
        .unwrap_or_else(|e| panic!("the session op failed: {e}"));
    out.push(measure(&format!("daemon_write_single{sfx}"), 30, |i| {
        rt.block_on(c.ctl("new_doc", json!({"path": format!("dw-{i}"), "view": "va"})))
            .unwrap_or_else(|e| panic!("new_doc: {e}"));
    }));
    drop(c);
    daemon_stop(run);
    // one untimed start and stop, so the timed starts open a current index
    let run = daemon_start(proj);
    drop(rt.block_on(daemon_ready(proj)));
    daemon_stop(run);
    out.push(measure_timed(&format!("daemon_cold_start{sfx}"), 3, |_| {
        let s = Instant::now();
        let run = daemon_start(proj);
        let c = rt.block_on(daemon_ready(proj));
        let took = s.elapsed();
        drop(c);
        daemon_stop(run);
        took
    }));
    out
}

/// Copies the project at `from` to `to` (no handle may be open on it), leaving out `.rdy/run`.
fn copy_project(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for e in std::fs::read_dir(from).expect("read_dir") {
        let p = e.expect("entry").path();
        let name = p.file_name().expect("a name");
        if name == "run"
            && p.parent()
                .and_then(|d| d.file_name())
                .is_some_and(|d| d == ".rdy")
        {
            continue;
        }
        let t = to.join(name);
        if p.is_dir() {
            copy_project(&p, &t);
        } else {
            std::fs::copy(&p, &t).expect("copy");
        }
    }
}

/// The daemon's mcp ops ([`daemon_mcp_ops`]) on a copy of the typical project under `parent`:
/// their big writes would otherwise grow the project the later ops (and the cold starts) open.
fn daemon_mcp_on_copy(proj: &std::path::Path, parent: &std::path::Path) -> Vec<Measure> {
    let copy = parent.join("p-mcp");
    copy_project(proj, &copy);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime");
    let run = daemon_start(&copy);
    let mut c = rt.block_on(daemon_ready(&copy));
    rt.block_on(c.ctl("session", json!({"actor": null, "run": null})))
        .unwrap_or_else(|e| panic!("the session op failed: {e}"));
    let out = rt.block_on(daemon_mcp_ops(&copy, &mut c));
    drop(c);
    daemon_stop(run);
    out
}

/// The writers of `daemon_write_8_clients`: the one that is timed and seven that keep writing.
const WRITE_CLIENTS: usize = 8;

/// Stops the daemon of a project at drop (`rdy serve --stop` as the human), so a panic in the
/// op leaves none behind.
struct StopServe {
    dir: std::path::PathBuf,
    env: Vec<(String, String)>,
}

impl Drop for StopServe {
    fn drop(&mut self) {
        let mut cmd = crate::daemon::human_command(&self.dir, &self.env, &["serve", "--stop"]);
        if let Err(e) = cmd.output() {
            eprintln!("rdy serve --stop did not run: {e}");
        }
    }
}

/// An `rdy mcp` proxy to the daemon of `dir` with a writer session `actor` and a doc of its own;
/// returns the client and the id of the doc's section.
fn write_client(
    dir: &std::path::Path,
    env: &[(String, String)],
    actor: &str,
) -> (crate::mcp::McpClient, String) {
    let budget = Duration::from_secs(120);
    let mut c = crate::mcp::McpClient::start_proxy_at(dir, env);
    c.call_within(
        "rdy_session",
        json!({"actor": actor, "role": "writer"}),
        budget,
    )
    .ok();
    let made = c
        .call_within("rdy_write", json!({"ops": [
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": actor.replace(':', "-"), "title": "Eight", "doc_type": "constraints"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "S"}}
        ]}), budget)
        .ok();
    let section = made["created"]["$s"]
        .as_str()
        .expect("the section id")
        .to_string();
    (c, section)
}

/// Waits for `count` ready signals. It takes the main side's sender, so a writer that dies before
/// it signals disconnects the channel and the wait returns an error at once; a writer that hangs
/// ends the wait at `within`.
fn wait_ready(
    tx: std::sync::mpsc::Sender<()>,
    rx: &std::sync::mpsc::Receiver<()>,
    count: usize,
    within: Duration,
) -> Result<(), String> {
    use std::sync::mpsc::RecvTimeoutError;
    drop(tx);
    let end = Instant::now() + within;
    for got in 0..count {
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(()) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!(
                    "a background writer ended before it was ready ({got} of {count} ready)"
                ));
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "the background writers were not ready within {within:?} ({got} of {count} ready)"
                ));
            }
        }
    }
    Ok(())
}

/// `daemon_write_8_clients` on a copy of the typical project under `parent`: the daemon is the
/// real one, started by the first `rdy mcp` proxy. Seven proxies write one claim after another
/// until the timed proxy has made its runs; each timed run is one `rdy_write` of one claim, its
/// durable flush included. The load is checked: every background writer must have written.
fn daemon_clients_ops(
    proj: &std::path::Path,
    parent: &std::path::Path,
    runs: usize,
) -> Vec<Measure> {
    use crate::mcp::Reply;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    let budget = Duration::from_secs(120);
    let copy = parent.join("p-8c");
    copy_project(proj, &copy);
    let (_cfg, env) = crate::fixtures::human_env("human:qa");
    let _stop = StopServe {
        dir: copy.clone(),
        env: env.clone(),
    };
    // the timed client first: its proxy starts the daemon the others find
    let (mut timed, section) = write_client(&copy, &env, "agent:perf8-0");
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel();
    let writers: Vec<_> = (1..WRITE_CLIENTS)
        .map(|k| {
            let (copy, env, stop, ready) = (copy.clone(), env.clone(), stop.clone(), ready_tx.clone());
            std::thread::spawn(move || {
                let (mut c, section) = write_client(&copy, &env, &format!("agent:perf8-{k}"));
                ready.send(()).expect("the timed side waits");
                let mut n = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let r = c.call_within(
                        "rdy_write",
                        json!({"ops": [{"op": "create", "type": "claim", "parent": section, "body": format!("Load {k} claim {n}.")}]}),
                        budget,
                    );
                    assert!(matches!(r, Reply::Ok(_)), "a background write: {r:?}");
                    n += 1;
                }
                n
            })
        })
        .collect();
    if let Err(e) = wait_ready(ready_tx, &ready_rx, WRITE_CLIENTS - 1, budget) {
        stop.store(true, Ordering::Relaxed);
        panic!("{e}");
    }
    let m = measure_timed("daemon_write_8_clients", runs, |i| {
        let args = json!({"ops": [{"op": "create", "type": "claim", "parent": section, "body": format!("Timed claim {i}.")}]});
        let s = Instant::now();
        let r = timed.call_within("rdy_write", args, budget);
        let took = s.elapsed();
        assert!(matches!(r, Reply::Ok(_)), "the timed write: {r:?}");
        took
    });
    stop.store(true, Ordering::Relaxed);
    let written: Vec<usize> = writers
        .into_iter()
        .map(|w| w.join().expect("a writer thread"))
        .collect();
    eprintln!("daemon_write_8_clients: the seven other clients wrote {written:?} claims");
    assert!(
        written.iter().all(|n| *n > 0),
        "a background client never wrote: the op did not run under load: {written:?}"
    );
    vec![m]
}

/// One JSON-RPC line out, and the reply with `id` back (other lines are skipped).
async fn mcp_call(
    w: &mut rdy_daemon::sys::WriteHalf,
    r: &mut tokio::io::BufReader<rdy_daemon::sys::ReadHalf>,
    id: u64,
    tool: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    mcp_send(w, id, tool, args).await;
    mcp_reply(r, id).await
}

async fn mcp_send(
    w: &mut rdy_daemon::sys::WriteHalf,
    id: u64,
    tool: &str,
    args: serde_json::Value,
) {
    use tokio::io::AsyncWriteExt;
    let line = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    w.write_all(format!("{line}\n").as_bytes())
        .await
        .expect("mcp write");
}

async fn mcp_reply(
    r: &mut tokio::io::BufReader<rdy_daemon::sys::ReadHalf>,
    id: u64,
) -> serde_json::Value {
    use tokio::io::AsyncBufReadExt;
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).await.expect("mcp read");
        assert!(n > 0, "the daemon closed the mcp connection");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        if v["id"] == json!(id) {
            return v;
        }
    }
}

/// The ops over an `mcp` connection to the daemon at `proj` (typical tier only), with `c` a
/// `ctl` connection that has a session: `daemon_mcp_overview` (one `rdy_overview` round trip)
/// and `daemon_read_during_big_write` (a `status` read on `c` while the mcp connection's write
/// of `MAX_OPS_PER_WRITE` claims runs on the writer; one write per run, its reply read after
/// the timed read).
async fn daemon_mcp_ops(proj: &std::path::Path, c: &mut Client) -> Vec<Measure> {
    use tokio::io::AsyncWriteExt;
    let hello = Hello {
        mcp_tools: None,
        rdy: PROTO_VERSION,
        version: "perf".into(),
        build: rdy_daemon::BUILD.to_string(),
        proto: Proto::Mcp,
        cwd: proj.to_path_buf(),
        project: rdy_daemon::RunDir::of_project(std::path::Path::new(&proj))
            .project_id()
            .expect("the project's .rdy"),
    };
    let stream = match rdy_daemon::connect(&RunDir::of_project(proj), &hello).await {
        Attempt::Ready(c) => c.into_stream(),
        other => panic!("the daemon did not answer the mcp hello: {other:?}"),
    };
    let (r, mut w) = rdy_daemon::sys::split(stream);
    let mut r = tokio::io::BufReader::new(r);
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": crate::mcp::PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "perf", "version": "0"}}});
    w.write_all(format!("{init}\n").as_bytes())
        .await
        .expect("mcp write");
    mcp_reply(&mut r, 1).await;
    w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .expect("mcp write");
    let mut id = 1;
    let mut next = || {
        id += 1;
        id
    };
    mcp_call(
        &mut w,
        &mut r,
        next(),
        "rdy_session",
        json!({"actor": "agent:perf", "role": "writer"}),
    )
    .await;
    let made = mcp_call(&mut w, &mut r, next(), "rdy_write", json!({"ops": [
        {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "perf-big", "title": "B", "doc_type": "constraints"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "S"}}
    ]})).await;
    let text = made["result"]["content"][0]["text"]
        .as_str()
        .expect("the write's result");
    let made: serde_json::Value = serde_json::from_str(text).expect("the write's json");
    let section = made["created"]["$s"]
        .as_str()
        .expect("the section id")
        .to_string();
    let mut out = vec![];
    let mut overview = vec![];
    for _ in 0..30 {
        let n = next();
        let s = Instant::now();
        mcp_call(&mut w, &mut r, n, "rdy_overview", json!({})).await;
        overview.push(s.elapsed());
    }
    let mut overview = overview.into_iter();
    out.push(measure_timed("daemon_mcp_overview", 30, |_| {
        overview.next().expect("a run")
    }));
    // per run: the worst of the status reads made until the write's reply arrives (the reply
    // is awaited on its own task, so every read but possibly the last overlaps the write)
    let mut during = vec![];
    let mut reads = 0usize;
    for run in 0..20 {
        let ops: Vec<_> = (0..rdy_mcp::tools::MAX_OPS_PER_WRITE)
            .map(|i| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Big {run} claim {i}.")}))
            .collect();
        let n = next();
        mcp_send(&mut w, n, "rdy_write", json!({"ops": ops})).await;
        let reply = tokio::spawn(async move {
            let v = mcp_reply(&mut r, n).await;
            (r, v)
        });
        let mut worst = Duration::ZERO;
        loop {
            let s = Instant::now();
            c.ctl("status", json!({})).await.expect("status");
            worst = worst.max(s.elapsed());
            reads += 1;
            if reply.is_finished() {
                break;
            }
            // a pause between reads, outside the timed region: the reads sample the write
            // rather than flood the daemon
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let (back, v) = reply.await.expect("the reply task");
        r = back;
        assert!(v["result"].is_object(), "the big write: {v}");
        during.push(worst);
    }
    eprintln!("daemon_read_during_big_write: {reads} status reads over 20 big writes");
    let mut during = during.into_iter();
    out.push(measure_timed("daemon_read_during_big_write", 20, |_| {
        during.next().expect("a run")
    }));
    out
}

/// The ops whose bounds the functional tests used to assert by the clock: hostile exports
/// refused, forged blob manifests refused, big packs resolved and their area lookups. Each on
/// its own fixture under `parent`, built outside the timed region.
fn bound_ops(parent: &std::path::Path) -> Vec<Measure> {
    use rdy_schema::{MAX_PATH_SEGMENTS, PackSet};
    let mut out = vec![];
    const DOC: &str = "- id: d-AAAAA\n  type: doc\n  order: a1\n  fields:\n    title: T\n    doc_type: page\n- id: s-AAAAA\n  type: section\n  parent: d-AAAAA\n  order: a1\n  fields:\n    title: Terms\n";
    let export = |name: &str| {
        let t = parent.join(name);
        std::fs::create_dir_all(t.join("docs")).expect("mkdir");
        std::fs::write(
            t.join("rdy-export.yaml"),
            "format: 2\npack: rdy-standard\nscope: canon\n",
        )
        .expect("manifest");
        t
    };
    // a 20 MB scalar in a doc file that does not validate
    let big = export("bound-big");
    std::fs::write(
        big.join("docs/big.yaml"),
        format!(
            "{DOC}- id: c-AAAAA\n  type: claim\n  parent: s-AAAAA\n  order: a2\n  body: \"{}\"\n  fields:\n    bogus: x\n",
            "x".repeat(20_000_000)
        ),
    )
    .expect("big doc");
    // a symlink loop under docs/
    let link = export("bound-link");
    crate::platform::symlink(&link.join("docs"), &link.join("docs/loop")).expect("symlink");
    let pack = PackSet::with_builtin()
        .resolve("rdy-standard")
        .expect("rdy-standard");
    for (op, dir) in [
        ("refuse_import_20mb_scalar", &big),
        ("refuse_import_symlink", &link),
    ] {
        out.push(measure_timed(op, 5, |i| {
            let proj = parent.join(format!("{op}-{i}"));
            std::fs::create_dir_all(&proj).expect("mkdir");
            let mut r = Rdy::init(&proj, "rdy-standard").expect("init");
            let s = Instant::now();
            r.import(&approver(), "import", dir)
                .expect_err("a hostile export is refused");
            s.elapsed()
        }));
    }
    out.push(measure("refuse_check_20mb_scalar", 5, |_| {
        rdy_engine::check_path(&pack, None, &big).expect("check runs");
    }));
    // forged chunk-kind manifests: 30,000 chunks of 1 MiB named by a manifest an agent uploaded
    {
        use rdy_store::kinds::{self, BlobManifest};
        const MIB: usize = 1024 * 1024;
        let proj = parent.join("bound-blob");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let mut r = Rdy::init(&proj, "rdy-standard").expect("init");
        let made = write(&mut r, "work", json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Tx", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}}
        ]))
        .expect("doc");
        let section = made.created["$s"].to_string();
        let chunk = r
            .store_mut()
            .write(vec![(kinds::BLOB_CHUNK, vec![9u8; MIB])])
            .expect("chunk")[0];
        let n = 30_000usize;
        let forged = postcard::to_allocvec(&BlobManifest {
            len: (n * MIB) as u64,
            chunks: vec![chunk; n],
        })
        .expect("manifest");
        let h = r
            .store_mut()
            .write(vec![(kinds::BLOB_CHUNK, forged)])
            .expect("forged")[0];
        out.push(measure("blob_forged_manifest_refuse", 5, |_| {
            assert!(!r.store().has_blob(&h).expect("has_blob"));
            r.store().get_blob(&h).expect_err("a forged manifest");
        }));
        out.push(measure("figure_forged_manifest_refuse", 5, |_| {
            let e = write(&mut r, "work", json!([{"op": "create", "type": "figure", "parent": section, "fields": {"blob": h.to_string(), "media_type": "image/png", "alt": "x"}}]))
                .expect_err("a figure naming a forged manifest");
            assert_eq!(e.code, "E_VALIDATION", "{e}");
        }));
    }
    // a thousand areas of a hundred globs each
    let mut areas = String::from("name: big\nversion: \"1\"\nextends: rdy-standard\nareas:\n");
    for a in 0..1000 {
        areas.push_str(&format!("  area{a}:\n    paths: ["));
        for g in 0..100 {
            areas.push_str(&format!("'f{a}/**/d{g}', "));
        }
        areas.push_str("]\n");
    }
    let mut resolved = None;
    out.push(measure("pack_resolve_1000_areas", 5, |_| {
        let mut set = PackSet::with_builtin();
        set.add_yaml(&areas).expect("areas yaml");
        resolved = Some(set.resolve("big").expect("resolve"));
    }));
    let p = resolved.expect("resolved at least once");
    out.push(measure("areas_lookup_100k_globs", 20, |_| {
        assert_eq!(p.areas_for_path("f999/x/y/d99"), vec!["area999"]);
    }));
    let mut set = PackSet::with_builtin();
    let pat = format!("{}/a", vec!["**"; 60].join("/"));
    set.add_yaml(&format!(
        "name: p\nversion: \"1\"\nextends: rdy-standard\nareas:\n  a: {{ paths: ['{pat}', '{}a'] }}\n",
        "*?".repeat(50)
    ))
    .expect("pathological yaml");
    let p = set.resolve("p").expect("resolve");
    let path = vec!["b"; MAX_PATH_SEGMENTS].join("/");
    out.push(measure("areas_lookup_pathological", 5, |_| {
        for _ in 0..100 {
            assert!(p.areas_for_path(&path).is_empty());
        }
    }));
    // two thousand block types
    let letters = b"abcdefghijklmnopqrstuvwxyz";
    let mut types = String::from("name: big\nversion: \"1\"\nblock_types:\n");
    for i in 0..2000 {
        let prefix = format!(
            "{}{}{}",
            letters[i % 26] as char,
            letters[(i / 26) % 26] as char,
            letters[(i / 676) % 26] as char
        );
        types.push_str(&format!("  t{i}: {{ prefix: {prefix} }}\n"));
    }
    out.push(measure("pack_resolve_2000_types", 5, |_| {
        let mut set = PackSet::with_builtin();
        let n = set.add_yaml(&types).expect("the 2,000-type pack is added");
        let p = set.resolve(&n).expect("the 2,000-type pack resolves");
        assert!(p.block_types.len() >= 2000);
    }));
    out
}

/// The ops over `rdy mcp --no-daemon` (the stdio server the mcp and mcp_pool tests drive), on
/// a fresh project under `parent`: `mcp_stdio_overview` (one `rdy_overview` call),
/// `mcp_stdio_write_max_ops` (a write of `MAX_OPS_PER_WRITE` claims) and
/// `mcp_stdio_oversized_line` (a 17 MiB request line, sent and refused). Each run is timed from
/// the send to the reply.
fn stdio_mcp_ops(parent: &std::path::Path) -> Vec<Measure> {
    use crate::mcp::{McpClient, Reply};
    let budget = Duration::from_secs(120);
    let proj = parent.join("stdio");
    std::fs::create_dir_all(&proj).expect("mkdir");
    drop(Rdy::init(&proj, "rdy-standard").expect("init"));
    let mut c = McpClient::start(&proj);
    c.call_within(
        "rdy_session",
        json!({"actor": "agent:perf", "role": "writer"}),
        budget,
    )
    .ok();
    let made = c
        .call_within("rdy_write", json!({"ops": [
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Big", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Terms"}}
        ]}), budget)
        .ok();
    let section = made["created"]["$s"]
        .as_str()
        .expect("the section id")
        .to_string();
    let mut out = vec![];
    out.push(measure("mcp_stdio_overview", 30, |_| {
        assert!(matches!(
            c.call_within("rdy_overview", json!({}), budget),
            Reply::Ok(_)
        ));
    }));
    out.push(measure_timed("mcp_stdio_write_max_ops", 5, |run| {
        let ops: Vec<_> = (0..rdy_mcp::tools::MAX_OPS_PER_WRITE)
            .map(|i| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Max {run} claim {i}.")}))
            .collect();
        let args = json!({"ops": ops});
        let s = Instant::now();
        let r = c.call_within("rdy_write", args, budget);
        let took = s.elapsed();
        assert!(matches!(r, Reply::Ok(_)), "the largest write: {r:?}");
        took
    }));
    let big = "x".repeat(17 * 1024 * 1024);
    out.push(measure_timed("mcp_stdio_oversized_line", 3, |_| {
        let id = c.next_id();
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"rdy_write","arguments":{{"message":"{big}","ops":[]}}}}}}"#
        );
        let s = Instant::now();
        c.send_raw_within(&line, budget);
        let reply = c.recv(id, budget);
        let took = s.elapsed();
        assert!(
            reply.to_string().contains("rdy_request_too_large"),
            "{reply}"
        );
        took
    }));
    out
}

/// The large tier (`RDY_QA_DEEP=1`): a ~50k-block project, ids seeded as for the typical tier,
/// landed, with twenty pending writes; the shared ops under the `_50k` names, and the daemon ops
/// (`daemon_write_single_50k`, `daemon_cold_start_50k`) once every in-process handle is closed. `version_position`
/// (its fixture is landing depth, not size), `cold_open_lagging`, `write_batch_200`,
/// `propose_land_500_flat` and `export_import` stay typical-only. The view ops (`tier_views`) run last
/// in both tiers.
fn run_large_tier(parent: &std::path::Path) -> Vec<Measure> {
    rdy_model::seed_ids_for_tests(0x7064_6566);
    let sfx = LARGE_SUFFIX;
    let proj = parent.join("p50");
    std::fs::create_dir_all(&proj).expect("mkdir");
    // 50 folders x 10 docs x 97 claims (+ section, doc, folder) ~ 50k blocks, in view `work`.
    let docs = testkit::generate_tree(&proj, 50, 10, 97);
    let mut r = Rdy::open(&proj).expect("open");
    land(&mut r, "work").expect("land work");
    let fx = fixture(&r, &docs);
    pending_writes(&mut r, &fx.section);
    let section = fx.section.to_string();
    let mut out = vec![];
    out.push(measure(&format!("write_single{sfx}"), LARGE_RUNS.write, |i| {
        write(
            &mut r,
            "va",
            json!([{"op": "create", "type": "claim", "parent": section, "body": format!("Single {i}.")}]),
        )
        .expect("write");
    }));
    tier_reads(&mut out, &mut r, &fx, sfx, &LARGE_RUNS);
    tier_edit_loop(&mut out, &mut r, &fx, sfx, &LARGE_RUNS);
    tier_render(&mut out, &r, parent, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_site_build(&mut out, &r, sfx, 3);
    drop(r);
    tier_cold_open(&mut out, &proj, sfx, 3);
    tier_render_cold(&mut out, &proj, parent, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_dump(&mut out, &proj, parent, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_dump_chain(&mut out, &proj, parent, &fx.section, &fx.claim, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_redaction(&mut out, &proj, parent, &fx.claim, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_clone(&mut out, &proj, parent, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_publication_costs(&mut out, &proj, parent, sfx, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_signatures(&mut out, &proj, parent, sfx, SIGNATURE_RUNS);
    sweep_scratch(parent, &LARGE_KEEP);
    tier_change_plan(&mut out, &proj, parent, sfx, &LARGE_RUNS, 3, PLAN_N);
    sweep_scratch(parent, &LARGE_KEEP);
    out.extend(daemon_ops(&proj, sfx));
    out.extend(site_ops(&proj, parent, &docs, &fx, sfx, &LARGE_RUNS));
    sweep_scratch(parent, &LARGE_KEEP);
    tier_site_profiles(&mut out, &proj, parent, &fx, sfx, 3, &LARGE_RUNS);
    sweep_scratch(parent, &LARGE_KEEP);
    // the view ops last, on a reopened project; no landing has rebased `vr` here, so one does
    let mut r = Rdy::open(&proj).expect("open");
    // as the daemon does after `ready`, outside every timer (plan M2e2)
    r.reconcile_transitions().expect("reconcile");
    prepare_rebased_view(&mut r, &fx, &LARGE_RUNS);
    tier_views(&mut out, &mut r, &fx, sfx, &LARGE_RUNS);
    tier_intake(&mut out, &mut r, sfx, LARGE_RUNS.view_ops);
    tier_inflight(&mut out, &mut r, &fx, sfx, &LARGE_RUNS, INFLIGHT_N);
    tier_tensions(
        &mut out,
        &mut r,
        &fx,
        sfx,
        &LARGE_RUNS,
        INFLIGHT_N,
        TENSION_CITING,
    );
    tier_reviews(&mut out, &mut r, sfx, &LARGE_RUNS, SPARSE_AREA_LARGE);
    tier_inbox(&mut out, &mut r, &fx, sfx, &LARGE_RUNS, 200);
    drop(r);
    // on projects of their own: the 10,000-block cases of the M3a operations
    tier_m3a(&mut out, parent, sfx, LARGE_RUNS.landing, &M3A_LARGE);
    sweep_scratch(parent, &LARGE_KEEP);
    // the SD1 upgrade row, on a project of its own (the other SD1 rows are typical-only)
    sd1_upgrade_large(
        &mut out,
        parent,
        LARGE_RUNS.landing,
        crate::snapshot_delta_fixture::PERF_UPGRADE,
    );
    sweep_scratch(parent, &LARGE_KEEP);
    // the dense fixture at ten times its docs and entities: ~50k blocks, on a project of its own
    tier_render_dense(&mut out, parent, LARGE_SUFFIX, 10, 3);
    sweep_scratch(parent, &LARGE_KEEP);
    out
}

/// What `qa-perf` runs: the gate workload, or the one-shot renderer measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerfMode {
    /// No argument: [`run_workload`], unchanged.
    Gate,
    /// `--renderer-10k`: [`renderer_10k`], a measurement the gate never runs (D-FY4VF).
    Renderer10k,
}

/// The text `qa-perf` prints, with exit code 2, for any argument list but the two it knows.
const PERF_USAGE: &str = "usage: qa-perf [--renderer-10k]";

/// Reads the arguments after the program name: none is the gate, exactly `--renderer-10k` is
/// the renderer measurement, anything else is the usage text.
pub fn perf_mode(args: &[String]) -> Result<PerfMode, String> {
    match args {
        [] => Ok(PerfMode::Gate),
        [flag] if flag == "--renderer-10k" => Ok(PerfMode::Renderer10k),
        _ => Err(PERF_USAGE.into()),
    }
}

/// Text blocks (claims) in each doc of the renderer corpus, besides its one section.
pub const TEXT_BLOCKS_PER_DOC: usize = 3;
/// Every this-many-th doc in tree order, starting with the first, also holds one diagram.
pub const DIAGRAM_EVERY: usize = 10;
/// The docs, from the first in tree order, that each hold one figure of the shared blob.
pub const SHARED_FIGURE_DOCS: usize = 10;
/// The diagram families, in the order the corpus cycles them: flowchart, class, sequence, state.
const DIAGRAM_FAMILIES: usize = 4;

/// The shape of the renderer corpus: folders of docs, numbered in the order the renderer walks them.
#[derive(Clone, Copy, Debug)]
pub struct DiagramCorpus {
    pub folders: usize,
    pub docs_per_folder: usize,
}

impl DiagramCorpus {
    /// The measured corpus: 1000 folders of ten docs.
    pub const RENDERER_10K: DiagramCorpus = DiagramCorpus {
        folders: 1000,
        docs_per_folder: 10,
    };
    /// The corpus the correctness tests build: 2 folders and 20 docs.
    pub const SAMPLE: DiagramCorpus = DiagramCorpus {
        folders: 2,
        docs_per_folder: 10,
    };

    pub fn docs(&self) -> usize {
        self.folders * self.docs_per_folder
    }

    /// The tree-order numbers of the docs that hold a diagram.
    pub fn diagram_docs(&self) -> impl Iterator<Item = usize> {
        (0..self.docs()).step_by(DIAGRAM_EVERY)
    }

    pub fn diagrams(&self) -> usize {
        self.diagram_docs().count()
    }

    /// Diagrams per family, in the order flowchart, class, sequence, state.
    pub fn per_family(&self) -> [usize; DIAGRAM_FAMILIES] {
        let mut counts = [0; DIAGRAM_FAMILIES];
        for k in 0..self.diagrams() {
            counts[k % DIAGRAM_FAMILIES] += 1;
        }
        counts
    }
}

/// The Mermaid source of the `k`-th diagram (0-based), which sits in doc number `doc_no`. The
/// family cycles with `k`; the doc number is in a label, so no two sources are equal and the
/// build draws one asset for each.
fn diagram_source(k: usize, doc_no: usize) -> String {
    match k % DIAGRAM_FAMILIES {
        0 => format!("graph TD\n    A[Intake {doc_no}] --> B[Review]\n    B --> C[Publish]"),
        1 => format!(
            "classDiagram\n    class Record{doc_no} {{\n        +String title\n        +check() bool\n    }}\n    Record{doc_no} --> Page : builds"
        ),
        2 => format!(
            "sequenceDiagram\n    participant A as Client {doc_no}\n    participant B as Service\n    A->>B: request {doc_no}\n    B-->>A: reply"
        ),
        _ => format!(
            "stateDiagram-v2\n    [*] --> Draft\n    Draft --> Review : submit {doc_no}\n    Review --> [*]"
        ),
    }
}

/// The path of every doc in `m`, in the order the renderer visits them: depth first, each
/// folder's children in sibling order.
fn docs_in_tree_order(m: &Materialized) -> Vec<String> {
    let mut out = vec![];
    let mut stack: Vec<_> = m.children(None).into_iter().rev().collect();
    while let Some(b) = stack.pop() {
        match b.block_type.as_str() {
            "doc" => out.push(m.path_of(&b.id).expect("a doc has a path")),
            "folder" => stack.extend(m.children(Some(&b.id)).into_iter().rev()),
            _ => {}
        }
    }
    out
}

/// Builds the renderer corpus in `project` and lands it: `generate_tree`'s folders of docs (one
/// section and [`TEXT_BLOCKS_PER_DOC`] claims each), then one diagram in every
/// [`DIAGRAM_EVERY`]-th doc and one figure of a single shared blob in each of the first
/// [`SHARED_FIGURE_DOCS`] docs. Returns the open project and the doc paths in tree order.
fn build_diagram_corpus(project: &std::path::Path, plan: DiagramCorpus) -> (Rdy, Vec<String>) {
    let made = testkit::generate_tree(
        project,
        plan.folders,
        plan.docs_per_folder,
        TEXT_BLOCKS_PER_DOC,
    );
    assert_eq!(made.len(), plan.docs());
    let mut r = Rdy::open(project).expect("open the corpus");
    let blob = r
        .store_mut()
        .put_blob(b"\x89PNG\r\n\x1a\n generic shared figure")
        .expect("put the shared blob")
        .to_string();
    let m = r
        .read()
        .materialized(&Scope::View("work".into()))
        .expect("work");
    // `generate_tree` lists docs in creation order; the renderer walks the tree
    let docs = docs_in_tree_order(&m);
    assert_eq!(
        docs.iter().collect::<BTreeSet<_>>(),
        made.iter().collect::<BTreeSet<_>>(),
        "the tree holds the docs that were made"
    );
    assert_eq!(docs.len(), plan.docs());
    let section_of = |n: usize| {
        let doc = m.resolve_path(&docs[n]).expect("doc path");
        m.children(Some(&doc))
            .first()
            .map(|b| b.id.to_string())
            .expect("the doc's section")
    };
    let mut ops: Vec<serde_json::Value> = vec![];
    for n in 0..SHARED_FIGURE_DOCS.min(plan.docs()) {
        ops.push(
            json!({"op": "create", "type": "figure", "parent": section_of(n),
            "fields": {"blob": blob, "media_type": "image/png", "alt": "Shared figure"}}),
        );
    }
    for (k, n) in plan.diagram_docs().enumerate() {
        ops.push(
            json!({"op": "create", "type": "diagram", "parent": section_of(n),
            "fields": {"lang": "mermaid", "alt": format!("Diagram {n}")},
            "body": diagram_source(k, n)}),
        );
    }
    drop(m);
    for batch in ops.chunks(100) {
        write(&mut r, "work", json!(batch)).expect("write the diagrams and figures");
    }
    land(&mut r, "work").expect("land the corpus");
    (r, docs)
}

/// What a rendered site holds, counted from its files (Task 12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderFacts {
    pub docs: usize,
    pub diagrams: usize,
    /// Every file in the output, the `.rdy-site` marker included.
    pub files: usize,
    pub bytes: usize,
    /// The bytes of the `.html` files.
    pub html_bytes: usize,
    /// The bytes inside every `<template data-copy-page hidden>`, as serialized.
    pub copy_bytes: usize,
    /// The bytes of the files under `assets/diagrams/` that end in `.svg`.
    pub svg_bytes: usize,
    /// The bytes of every sidebar `nav` element, tags included.
    pub sidebar_bytes: usize,
    pub copy_max_page_bytes: usize,
    pub sidebar_max_page_bytes: usize,
}

const COPY_OPEN: &[u8] = b"<template data-copy-page hidden>";
const COPY_CLOSE: &[u8] = b"</template>";
const SIDEBAR_OPEN: &[u8] = b"<nav aria-label=\"Pages\"";
const SIDEBAR_CLOSE: &[u8] = b"</nav>";

fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|at| at + from)
}

/// The sum of the byte lengths of every `open`..`close` span in `html`: with `inner`, the bytes
/// between the two (the markers excluded); without, the bytes from the start of `open` to the
/// end of `close`. An `open` that is never closed counts nothing.
fn span_bytes(html: &[u8], open: &[u8], close: &[u8], inner: bool) -> usize {
    let (mut at, mut sum) = (0, 0);
    while let Some(start) = find_bytes(html, open, at) {
        let Some(end) = find_bytes(html, close, start + open.len()) else {
            break;
        };
        sum += if inner {
            end - (start + open.len())
        } else {
            end + close.len() - start
        };
        at = end + close.len();
    }
    sum
}

fn walk_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

impl RenderFacts {
    /// One page's Copy payload bytes and sidebar bytes.
    pub fn page(path: &std::path::Path) -> std::io::Result<(usize, usize)> {
        let html = std::fs::read(path)?;
        Ok((
            span_bytes(&html, COPY_OPEN, COPY_CLOSE, true),
            span_bytes(&html, SIDEBAR_OPEN, SIDEBAR_CLOSE, false),
        ))
    }

    /// Counts the site at `out` from its files, for a corpus of `docs` docs and `diagrams`
    /// diagrams.
    pub fn of(out: &std::path::Path, docs: usize, diagrams: usize) -> std::io::Result<Self> {
        let mut paths = vec![];
        walk_files(out, &mut paths)?;
        let mut f = RenderFacts {
            docs,
            diagrams,
            files: paths.len(),
            bytes: 0,
            html_bytes: 0,
            copy_bytes: 0,
            svg_bytes: 0,
            sidebar_bytes: 0,
            copy_max_page_bytes: 0,
            sidebar_max_page_bytes: 0,
        };
        let svg_dir = out.join("assets").join("diagrams");
        for path in &paths {
            let len = std::fs::metadata(path)?.len() as usize;
            f.bytes += len;
            if path.extension().is_some_and(|e| e == "html") {
                f.html_bytes += len;
                let (copy, sidebar) = Self::page(path)?;
                f.copy_bytes += copy;
                f.sidebar_bytes += sidebar;
                f.copy_max_page_bytes = f.copy_max_page_bytes.max(copy);
                f.sidebar_max_page_bytes = f.sidebar_max_page_bytes.max(sidebar);
            } else if path.starts_with(&svg_dir) && path.extension().is_some_and(|e| e == "svg") {
                f.svg_bytes += len;
            }
        }
        Ok(f)
    }

    /// The one stable stderr line of the measurement.
    pub fn line(&self) -> String {
        format!(
            "render_diagrams_10k: docs={} diagrams={} files={} bytes={} html_bytes={} copy_bytes={} svg_bytes={} sidebar_bytes={} copy_max_page_bytes={} sidebar_max_page_bytes={}",
            self.docs,
            self.diagrams,
            self.files,
            self.bytes,
            self.html_bytes,
            self.copy_bytes,
            self.svg_bytes,
            self.sidebar_bytes,
            self.copy_max_page_bytes,
            self.sidebar_max_page_bytes
        )
    }
}

/// The one-shot renderer measurement (D-FY4VF; `qa-perf --renderer-10k`). Builds and lands the
/// 10k-doc corpus (1000 diagrams, one shared figure blob), captures one `ReadState`, makes an
/// empty output directory, and times the whole of `render_site` of canon into it: a fresh
/// render with the prepared state and no earlier rendered-site cache. The build, the landing,
/// the byte counts and the cleanup are outside the timer. It returns one `Measure`,
/// `render_diagrams_10k`, with one run; nothing compares it with a baseline.
///
/// Before it returns it prints, to stderr, the fact line ([`RenderFacts::line`]) and one line
/// for the first authored doc in tree order.
pub fn renderer_10k() -> Vec<Measure> {
    rdy_model::seed_ids_for_tests(0x7231_306b);
    let plan = DiagramCorpus::RENDERER_10K;
    let dir = tempfile::tempdir().expect("tempdir");
    let (r, docs) = build_diagram_corpus(&dir.path().join("p"), plan);
    let state = r.read();
    let out = dir.path().join("site");
    std::fs::create_dir_all(&out).expect("mkdir the output directory");
    let measure = measure_timed("render_diagrams_10k", 1, |_| {
        let s = Instant::now();
        rdy_render::render_site(&state, &Scope::Canon, &out).expect("render the corpus");
        s.elapsed()
    });
    let facts = RenderFacts::of(&out, plan.docs(), plan.diagrams()).expect("count the output");
    eprintln!("{}", facts.line());
    let (copy, sidebar) =
        RenderFacts::page(&out.join(format!("{}.html", docs[0]))).expect("the first doc's page");
    eprintln!(
        "render_diagrams_10k first_doc: path={} copy_bytes={copy} sidebar_bytes={sidebar}",
        docs[0]
    );
    // the diagram cache the build filled (D-XM8MP): a reported fact, never a gate
    let rows = state.reader().diagram_cache().rows_for_tests();
    drop(state);
    drop(r);
    let project = dir.path().join("p");
    let (index_bytes, reopen_ms, r) = reopen_measured(&project);
    // a full cache: 63 rows of 1 MiB payloads, 66,068,919 counted bytes, under the bound
    let cache = r.read().reader().diagram_cache();
    let payload = vec![b'x'; 1_048_576];
    let mut value = vec![1u8];
    value.extend_from_slice(&Hash::of(&payload).0);
    value.extend_from_slice(&payload);
    for i in 0..63u64 {
        let mut key = vec![0xFF; 32];
        key.extend_from_slice(&i.to_le_bytes());
        cache.put_raw_for_tests(&key, &value);
    }
    let full_rows = cache.rows_for_tests();
    drop(cache);
    drop(r);
    let (full_index_bytes, full_reopen_ms, r) = reopen_measured(&project);
    drop(r);
    eprintln!(
        "render_diagrams_10k cache: rows={rows} index_bytes={index_bytes} reopen_ms={reopen_ms} full_rows={full_rows} full_index_bytes={full_index_bytes} full_reopen_ms={full_reopen_ms}"
    );
    vec![measure]
}

/// The bytes of `project`'s index file, then the milliseconds of one open of the project, and
/// the open project.
fn reopen_measured(project: &std::path::Path) -> (u64, u128, Rdy) {
    let index = project
        .join(".rdy")
        .join(rdy_store::layout::STORE_DIR)
        .join("index.redb");
    let bytes = std::fs::metadata(&index).expect("the index file").len();
    let s = Instant::now();
    let r = Rdy::open(project).expect("reopen the corpus");
    (bytes, s.elapsed().as_millis(), r)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// nb7 (r-TPD3E, the 25 ms ceiling at 100,000 blocks): `brief_doc`'s path over the fixture
    /// doc in a view of exactly 100,000 blocks, where one entity and two tied content blocks
    /// give the doc's claims section and entity neighbors. Bench only: the orchestrator runs it
    /// (`--ignored --nocapture`) and checks the p95. The result is printed as `brief_doc` with a
    /// `blocks=100000` label and joins no baseline comparison; completeness is asserted outside
    /// the timer, never a time.
    #[test]
    #[ignore = "bench only: the orchestrator runs the 100,000-block briefing probe"]
    fn nb7_brief_doc_at_hundred_thousand_blocks() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 100, 10, 97);
        let mut r = Rdy::open(&proj).expect("open");
        // through the store: the one ~99,100-block change is past the per-proposal assessment
        // reach (100,000 with rule-added blocks; KNOWN-ISSUES 120), so `land` finds no stored
        // assessment; the canon is the same
        crate::fixtures::land_with_a_tie(&mut r, "work");
        let fx = fixture(&r, &docs);
        let other = r
            .read()
            .resolve_path(&Scope::Canon, &docs[1])
            .expect("a second doc");
        let other_section = {
            let m = r.read().materialized(&Scope::Canon).expect("canon");
            m.children(Some(&other))[0].id.clone()
        };
        let eb = Scope::View("eb".into());
        // setup, untimed: the entity and a tied claim in the fixture section, a tied claim in
        // the second doc
        let w = write(
            &mut r,
            "eb",
            json!([
                {"op": "create", "type": "entity", "id": "$e", "parent": fx.section.to_string(), "fields": {"name": "Gauge"}},
                {"op": "create", "type": "claim", "id": "$t1", "parent": fx.section.to_string(), "body": "The near tie uses {{$e}}."},
                {"op": "create", "type": "claim", "id": "$t2", "parent": other_section.to_string(), "body": "The far tie uses {{$e}}."}
            ]),
        )
        .expect("the ties");
        let (entity, t2) = (w.created["$e"].clone(), w.created["$t2"].clone());
        // padding in a doc of its own, outside the fixture path, to exactly 100,000 blocks
        let n = r.read().materialized(&eb).expect("eb").len();
        assert!(n < 100_000, "{n} blocks before the padding");
        let pad = write(
            &mut r,
            "eb",
            json!([{"op": "create", "type": "doc", "fields": {"name": "padding", "title": "Padding", "doc_type": "constraints"}}]),
        )
        .expect("the padding doc")
        .created["op0"]
            .clone();
        let mut left = 100_000 - n - 1;
        let mut k = 0;
        while left > 0 {
            let chunk = left.min(1_000);
            let ops: Vec<serde_json::Value> = (0..chunk)
                .map(|i| json!({"op": "create", "type": "prose", "parent": pad, "body": format!("Padding {}.", k + i)}))
                .collect();
            write(&mut r, "eb", serde_json::Value::Array(ops)).expect("padding");
            k += chunk;
            left -= chunk;
        }
        assert_eq!(r.read().materialized(&eb).expect("eb").len(), 100_000);
        let cov = Coverage {
            ids: vec![],
            path: Some(fx.doc_path.clone()),
        };
        let claim = fx.claim.to_string();
        let sample = measure_timed("brief_doc", LARGE_RUNS.read, |i| {
            // the anchor's body changes before each sample: the size stays fixed
            write(
                &mut r,
                "eb",
                json!([{"op": "update", "id": claim, "body": format!("Anchor {i}.")}]),
            )
            .expect("edit the anchor");
            let s = Instant::now();
            let b = r.read().brief(&eb, &cov, None).expect("brief");
            b.register(&r.briefs());
            let took = s.elapsed();
            assert!(b.covers > 0);
            took
        });
        println!(
            "{} blocks=100000 median_ms={:.3} p95_ms={:.3} runs={}",
            sample.op, sample.median_ms, sample.p95_ms, sample.runs
        );
        // untimed: every page, every neighbor once, the counts on each page
        let first = r.read().brief(&eb, &cov, None).expect("brief");
        first.register(&r.briefs());
        let full = r.read().brief(&eb, &cov, Some(usize::MAX)).expect("brief");
        let mut seen = first.neighbors.clone();
        let mut next = first.next.clone();
        let mut pages = 1;
        while let Some(c) = next {
            let p = r
                .read()
                .brief_page(&eb, &r.briefs(), &c, None)
                .expect("page");
            assert_eq!(p.neighbors_by_doc, full.neighbors_by_doc);
            seen.extend(p.neighbors.clone());
            next = p.next.clone();
            pages += 1;
            assert!(pages < 10_000, "paging does not end");
        }
        assert_eq!(seen, full.neighbors);
        // the fixture section's 97 claims and the near tie are each other's section
        // neighbors; the far tie is the near tie's entity neighbor
        let section: Vec<&rdy_engine::neighbors::Neighbor> = seen
            .iter()
            .filter(|x| x.via == rdy_engine::neighbors::NeighborVia::Section)
            .collect();
        assert_eq!(section.len(), 98);
        let far: Vec<&rdy_engine::neighbors::Neighbor> = seen
            .iter()
            .filter(|x| x.via == rdy_engine::neighbors::NeighborVia::Entity)
            .collect();
        assert_eq!(far.len(), 1);
        assert_eq!(
            (far[0].block.as_str(), far[0].entity.as_deref()),
            (t2.as_str(), Some(entity.as_str()))
        );
        let counts: Vec<(String, usize)> = full
            .neighbors_by_doc
            .iter()
            .map(|c| (c.doc.clone(), c.count))
            .collect();
        let doc = r
            .read()
            .resolve_path(&Scope::Canon, &fx.doc_path)
            .expect("doc")
            .to_string();
        // in doc path order: the fixture doc (area-0/doc-0) before the second (area-0/doc-1)
        assert_eq!(counts, vec![(doc, 98), (other.to_string(), 1)]);
        println!(
            "brief_doc blocks=100000 neighbors={} pages={pages}",
            seen.len()
        );
    }

    fn m(op: &str, median: f64) -> Measure {
        Measure {
            op: op.into(),
            median_ms: median,
            p95_ms: median,
            runs: 1,
        }
    }

    #[test]
    fn hperf1_the_history_ops_state_their_targets() {
        for op in [
            "history_100",
            "last_changes_doc",
            "log_page_20",
            "last_changes_doc_50k",
        ] {
            assert!(spec_target(op).unwrap().contains("< 5 ms p95"), "{op}");
        }
        assert!(
            spec_target("last_changes_doc_50k")
                .unwrap()
                .contains("large tier")
        );
        assert!(spec_target("log_full").unwrap().contains("no spec target"));
    }

    /// The paused rule (FW-PF3 D-PACK3) changed this pin: a targeted row regresses at a median
    /// of 2x its baseline, with no margin by op class and no absolute floor; a row with no spec
    /// target is recorded.
    #[test]
    fn regressions_need_both_the_margin_and_the_floor() {
        let base = Baseline {
            machine: "x".into(),
            ops: [
                ("context".to_string(), m("context", 0.01)),
                ("render".to_string(), m("render", 100.0)),
                ("write_single".to_string(), m("write_single", 20.0)),
                (
                    "propose_land_500_flat".to_string(),
                    m("propose_land_500_flat", 20.0),
                ),
            ]
            .into(),
        };
        let v = compare(
            Some(&base),
            &[
                m("context", 0.05),
                m("render", 126.0),
                m("write_single", 29.0),
                m("propose_land_500_flat", 1000.0),
            ],
            Mode::Compare,
        );
        assert!(!v[0].pass, "+400% fails: no absolute floor");
        assert!(v[1].pass, "+26% is under 2x");
        assert!(v[2].pass, "+45% is under 2x");
        assert_eq!(
            (v[3].status, v[3].pass),
            (Status::Recorded, true),
            "no spec target: recorded at any ratio"
        );
        let v = compare(Some(&base), &[m("write_single", 39.9)], Mode::Compare);
        assert!(v[0].pass, "a write gets no other margin: under 2x passes");
        let v = compare(Some(&base), &[m("write_single", 40.0)], Mode::Compare);
        assert!(!v[0].pass, "and 2x fails");
        assert!(
            !compare(None, &[m("history_100", 1e9)], Mode::Compare)[0].pass,
            "a targeted row with no baseline and no spec ceiling is unbaselined, and fails (hd6)"
        );
    }

    /// The paused rule (FW-PF3 D-PACK3) changed the write case: an fsync op has no 2 ms floor
    /// any more, so 0.6 -> 2.4 ms (4x) fails like a read.
    #[test]
    fn msw6_a_sub_floor_read_that_regresses_many_fold_fails() {
        let base = Baseline {
            machine: "x".into(),
            ops: [
                ("tree_full_memo".to_string(), m("tree_full_memo", 0.0001)),
                ("brief_doc".to_string(), m("brief_doc", 0.20)),
                ("write_single".to_string(), m("write_single", 0.6)),
            ]
            .into(),
        };
        let v = compare(
            Some(&base),
            &[
                m("tree_full_memo", 1.3),
                m("brief_doc", 0.22),
                m("write_single", 2.4),
            ],
            Mode::Compare,
        );
        assert!(
            !v[0].pass,
            "0.0001 -> 1.3 ms is a 13,000x regression: {:?}",
            v[0]
        );
        assert!(v[1].pass, "+10% is under 2x");
        assert!(
            !v[2].pass,
            "an fsync op has no disk-noise floor under the paused rule: {:?}",
            v[2]
        );
    }

    #[test]
    fn msw6_a_spec_ceiling_fails_with_no_baseline_and_inside_the_margin() {
        let over = Measure {
            op: "tree_full".into(),
            median_ms: 4.2,
            p95_ms: 5.5,
            runs: 20,
        };
        assert!(
            !compare(None, std::slice::from_ref(&over), Mode::Compare)[0].pass,
            "p95 over the 5 ms ceiling, no baseline"
        );
        let base = Baseline {
            machine: "x".into(),
            ops: [(
                "tree_full".to_string(),
                Measure {
                    median_ms: 4.0,
                    ..over.clone()
                },
            )]
            .into(),
        };
        assert!(
            !compare(Some(&base), &[over], Mode::Compare)[0].pass,
            "+5% is inside the margin but over the ceiling"
        );
    }

    /// The paused rule (FW-PF3 D-PACK3) changed this pin: a targeted row with no baseline fails;
    /// a row with no spec target is recorded without one, in every mode.
    #[test]
    fn hd6_an_op_with_no_baseline_fails_unless_it_is_being_recorded() {
        let base = Baseline {
            machine: "x".into(),
            ops: [("write_single".to_string(), m("write_single", 0.6))].into(),
        };
        let v = compare(
            Some(&base),
            &[m("write_single", 0.6), m("history_100", 1.0)],
            Mode::Compare,
        );
        assert_eq!((v[0].status, v[0].pass), (Status::Pass, true));
        assert_eq!((v[1].status, v[1].pass), (Status::Unbaselined, false));
        let v = compare(Some(&base), &[m("history_100", 1.0)], Mode::Record);
        assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true));
        // the no-target exemption: no baseline, and still recorded when compared
        for mode in [Mode::Compare, Mode::Record] {
            let v = compare(Some(&base), &[m("log_full", 1.0)], mode);
            assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true));
        }
    }

    #[test]
    fn hd6_an_unknown_machine_class_is_recorded_not_compared_and_fails() {
        let v = not_compared(&[m("log_full", 1.0)]);
        assert_eq!((v[0].status, v[0].pass), (Status::NotCompared, false));
        assert_eq!(Status::NotCompared.label(), "RECORDED, NOT COMPARED");
    }

    #[test]
    fn hd6_the_not_compared_note_sends_perf_to_a_baselined_class_first() {
        assert_eq!(
            not_compared_note("macos-arm64"),
            "No baseline for `macos-arm64`: recorded, not compared. Run perf on a machine class that crates/rdy-qa/qa-baseline.json holds, or pass --skip-perf. Add a machine class only when the project decides to: two runs within 10%, then cargo qa --rebaseline, then commit the file."
        );
    }

    #[test]
    fn hd6_a_missing_machine_class_without_rebaseline_writes_nothing() {
        let d = tier_decision(true, false);
        assert_eq!(d, TierDecision::NotCompared);
        assert!(
            !d.writes_baseline(),
            "a missing class never writes the file"
        );
        assert_eq!(tier_decision(true, true), TierDecision::Rebaseline);
        assert_eq!(tier_decision(false, true), TierDecision::Rebaseline);
        assert!(TierDecision::Rebaseline.writes_baseline());
        let d = tier_decision(false, false);
        assert_eq!(d, TierDecision::Compare);
        assert!(!d.writes_baseline());
    }

    #[test]
    fn hd6_a_spec_ceiling_fails_in_every_mode() {
        let over = Measure {
            op: "tree_full".into(),
            median_ms: 4.2,
            p95_ms: 5.5,
            runs: 20,
        };
        for v in [
            compare(None, std::slice::from_ref(&over), Mode::Compare),
            compare(None, std::slice::from_ref(&over), Mode::Record),
            not_compared(std::slice::from_ref(&over)),
        ] {
            assert_eq!((v[0].status, v[0].pass), (Status::OverCeiling, false));
        }
    }

    #[test]
    fn hd6_a_regression_is_named() {
        let base = Baseline {
            machine: "x".into(),
            ops: [("brief_doc".to_string(), m("brief_doc", 0.20))].into(),
        };
        let v = compare(Some(&base), &[m("brief_doc", 0.40)], Mode::Compare);
        assert_eq!((v[0].status, v[0].pass), (Status::Regressed, false));
        assert_eq!(Status::Regressed.label(), "REGRESSED");
    }

    #[test]
    fn cold_reads_drop_the_caches_before_the_timed_region_and_rebuild_inside_it() {
        let (_d, mut r) = crate::fixtures::project();
        let res = write(&mut r, "work", json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"title": "Tx", "doc_type": "page"}}
        ]))
        .unwrap();
        let doc = BlockId::parse(&res.created["$d"]).unwrap();
        let work = Scope::View("work".into());
        r.read().context(&work, &doc).unwrap();
        assert_eq!(r.read().is_built(&work), (true, true), "warm before");
        let mut at_start = None;
        let (_, took) = cold(&mut r, |r| {
            at_start = Some(r.read().is_built(&work));
            r.read().context(&work, &doc).unwrap()
        });
        assert_eq!(at_start, Some((false, false)), "the timed body starts cold");
        assert_eq!(r.read().is_built(&work), (true, true), "the body rebuilt");
        assert!(took > std::time::Duration::ZERO);
    }

    #[test]
    fn the_machine_class_has_no_hostname() {
        let c = machine_class();
        let host = std::process::Command::new("hostname")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        assert!(host.is_empty() || !c.contains(&host), "{c}");
        assert_eq!(c.matches(" / ").count(), 2, "{c}");
    }

    /// wx33g: on Windows the class names the system, the processor and the file system, so the
    /// report header never reads `unknown` there.
    #[test]
    fn wx33g_the_machine_class_is_read_on_windows() {
        let c = machine_class();
        if cfg!(windows) {
            assert!(!c.contains("unknown"), "{c}");
            assert!(c.starts_with("Microsoft Windows"), "{c}");
        }
        assert_eq!(c.matches(" / ").count(), 2, "{c}");
    }

    #[test]
    fn the_write_target_is_stated_per_hardware_class() {
        let t = spec_target("write_single").unwrap();
        assert!(
            t.contains("Linux NVMe") && t.contains("one durable flush"),
            "{t}"
        );
        assert!(
            spec_target("cold_open_lagging")
                .unwrap()
                .contains("catch-up")
        );
    }

    #[test]
    fn tier1_large_tier_ops_carry_the_typical_targets() {
        for op in ["context", "render", "write_single"] {
            let typical = spec_target(op).unwrap();
            let large = spec_target(&format!("{op}_50k")).unwrap();
            assert!(!typical.contains("large tier"), "{op}: {typical}");
            assert!(
                large.contains(&typical) && large.contains(LARGE_TIER_NOTE),
                "{op}_50k: {large}"
            );
        }
        assert!(
            spec_target("view_materialize_cold_50k")
                .unwrap()
                .contains("< 50 ms cold")
        );
        assert_eq!(spec_target("nonsense_50k"), None);
    }

    #[test]
    fn tier1_the_new_ops_state_their_targets() {
        assert!(
            spec_target("tree_full_memo")
                .unwrap()
                .contains("memoised per canon head")
        );
        assert!(
            spec_target("view_materialize_cold")
                .unwrap()
                .contains("< 50 ms cold")
        );
        assert!(
            spec_target("view_materialize_incremental")
                .unwrap()
                .contains("< 1 ms incremental")
        );
        assert!(spec_target("version_position_cached").is_some());
    }

    #[test]
    fn vperf1_the_view_ops_state_their_targets() {
        for op in [
            "include_200",
            "exclude_cold",
            "view_cold",
            "view_incremental",
            "land_rebase_50",
            "view_ls_50",
            "view_materialize_after_rebase",
        ] {
            let t = spec_target(op).unwrap_or_else(|| panic!("{op} has no target text"));
            let large = spec_target(&format!("{op}_50k")).unwrap();
            assert!(
                large.contains(&t) && large.contains(LARGE_TIER_NOTE),
                "{op}"
            );
        }
        let t = spec_target("view_materialize_after_rebase").unwrap();
        assert!(
            t.contains("< 50 ms cold") && t.contains("unpinned view") && t.contains("rebased"),
            "{t}"
        );
        assert!(
            spec_target("land_rebase_50")
                .unwrap()
                .contains("< 100 ms p95")
        );
        assert!(
            spec_target("view_incremental")
                .unwrap()
                .contains("< 1 ms incremental")
        );
        for op in ["include_200", "exclude_cold", "land_rebase_50"] {
            assert!(fsync_bound(op), "{op} ends in a durable flush");
        }
        assert!(!fsync_bound("view_cold") && !fsync_bound("view_ls_50"));
    }

    /// The view ops run end to end on a small tree, with every precondition `tier_views` asserts
    /// (the rebased `vr`, exactly the stated number of live views at the landing).
    #[test]
    fn vperf1_the_view_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        prepare_rebased_view(&mut r, &fx, &runs);
        let mut out = vec![];
        tier_views(&mut out, &mut r, &fx, "", &runs);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "view_materialize_after_rebase",
                "include_200",
                "exclude_cold",
                "view_cold",
                "view_incremental",
                "land_rebase_50",
                "view_ls_50",
                "brief_inflight_50",
                "view_consequences_200",
                "landing_consequences"
            ]
        );
        for m in &out {
            assert!(m.median_ms > 0.0 || m.op == "view_incremental", "{m:?}");
        }
    }

    /// The in-flight ops run end to end on a small tree (n scaled down to the tree's claims).
    #[test]
    fn d1perf1_the_inflight_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        let mut out = vec![];
        tier_inflight(&mut out, &mut r, &fx, "", &runs, 40);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "inflight_build_1k",
                "inflight_carry",
                "context_inflight_1k",
                "impact_inflight_1k",
                "context_view_1k",
                "impact_view_1k",
                "coord_build_1k"
            ]
        );
    }

    const SG_WRITE_8: &str = "recorded, no spec target: one rdy_write through the daemon while seven other MCP clients write (the write target of M2 spec 15.1 is for one writer; compare with daemon_write_single)";
    const SG_CHECK_ALL: &str =
        "recorded, no spec target: the invariant checker over canon and every open view (D-XH24M)";

    #[test]
    fn sgperf1_the_m2g_ops_state_their_targets() {
        assert_eq!(
            spec_target("daemon_write_8_clients").as_deref(),
            Some(SG_WRITE_8)
        );
        assert_eq!(
            spec_target("invariants_check_all").as_deref(),
            Some(SG_CHECK_ALL)
        );
        assert!(spec_ceiling_ms("daemon_write_8_clients").is_none());
        assert!(spec_ceiling_ms("invariants_check_all").is_none());
        assert!(fsync_bound("daemon_write_8_clients"));
        assert!(!fsync_bound("invariants_check_all"));
    }

    /// A writer thread that dies before it signals ready must end the wait with an error, not
    /// hang it (the main side's own sender must not keep the channel open).
    #[test]
    fn sgperf1_a_writer_that_dies_before_ready_ends_the_wait() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let theirs = tx.clone();
        let dead = std::thread::spawn(move || {
            let _held = theirs;
            panic!("the writer died before it was ready");
        });
        let started = Instant::now();
        let r = wait_ready(tx, &rx, 1, Duration::from_secs(30));
        assert!(dead.join().is_err());
        let e = r.expect_err("a dead writer fails the wait");
        assert!(e.contains("ended before it was ready"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// A writer that stays alive but never signals ends the wait at the time limit.
    #[test]
    fn sgperf1_a_writer_that_never_signals_times_out() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let _alive = tx.clone();
        let e = wait_ready(tx, &rx, 1, Duration::from_millis(200)).expect_err("times out");
        assert!(e.contains("not ready within"), "{e}");
    }

    /// Ready writers pass the wait.
    #[test]
    fn sgperf1_ready_writers_pass_the_wait() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        for _ in 0..3 {
            let t = tx.clone();
            std::thread::spawn(move || t.send(()).unwrap());
        }
        wait_ready(tx, &rx, 3, Duration::from_secs(30)).expect("all ready");
    }

    /// Every op the gate can run: those the baseline holds, those `spec_target` names (and their
    /// `_50k` twins), and the ops of this plan. No target says p99: a target is the p95 of the
    /// timed runs, and rdy does not measure p99 (D-ANNKF). The live site's proposed targets are
    /// no exception (final review I2).
    #[test]
    fn sgperf1_no_target_says_p99() {
        let src = include_str!("perf.rs");
        let from = src.find("fn spec_target(").expect("spec_target");
        let body = &src[from..from + src[from..].find("\n}\n").expect("its end")];
        let mut ops: std::collections::BTreeSet<String> = body
            .split('"')
            .skip(1)
            .step_by(2)
            .filter(|t| {
                !t.is_empty()
                    && t.chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
            .map(str::to_string)
            .collect();
        let large: Vec<String> = ops.iter().map(|op| format!("{op}_50k")).collect();
        ops.extend(large);
        let baseline: serde_json::Value =
            serde_json::from_str(include_str!("../qa-baseline.json")).expect("the baseline parses");
        for class in baseline["classes"].as_object().expect("classes").values() {
            ops.extend(class["ops"].as_object().expect("ops").keys().cloned());
        }
        ops.extend([
            "daemon_write_8_clients".into(),
            "invariants_check_all".into(),
        ]);
        assert!(ops.len() > 100, "{} ops", ops.len());
        for op in [
            "site_event_after_land_50k",
            "site_get_page",
            "site_get_page_50k",
        ] {
            assert!(ops.contains(op), "guard: {op} is covered");
        }
        let mut said = vec![];
        for op in &ops {
            if spec_target(op).is_some_and(|t| t.contains("p99")) {
                said.push(op.as_str());
            }
        }
        assert!(said.is_empty(), "these targets say p99: {said:?}");
        assert!(!body.contains("p99"), "no target text says p99");
    }

    /// The two M2g ops run end to end on a small tree: the checker after the view ops, and the
    /// eight clients through real proxies to a daemon of their own.
    #[test]
    fn sgperf1_the_m2g_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7367_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        prepare_rebased_view(&mut r, &fx, &runs);
        let mut out = vec![];
        tier_views(&mut out, &mut r, &fx, "", &runs);
        rdy_model::unseed_ids_for_tests();
        let mut ops = vec![];
        tier_invariants(&mut ops, &r, 2);
        crate::invariants::check_all(&r).unwrap_or_else(|v| panic!("violations: {v:?}"));
        drop(r);
        ops.extend(daemon_clients_ops(&proj, dir.path(), runs.write));
        let names: Vec<&str> = ops.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, ["invariants_check_all", "daemon_write_8_clients"]);
        for m in &ops {
            assert!(m.median_ms > 0.0, "{m:?}");
        }
        // final review M11 (minors item 26): the timed writes are `runs.write`, as PERF.md says
        assert_eq!(ops[1].runs, runs.write);
    }

    /// The site review ops run end to end on a small tree: landed, tagged, landed again, with two
    /// open views. Each op has a reported target and no spec ceiling.
    #[test]
    fn srperf1_the_site_review_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7372_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        r.tag(&approver(), "v0.1.0", None, None).expect("tag");
        doc_write(&mut r, "after", "after-tag");
        land(&mut r, "after").expect("land after the tag");
        doc_write(&mut r, "ra", "ra-doc");
        doc_write(&mut r, "rb", "rb-doc");
        let mut out = vec![];
        tier_diff_since(&mut out, &r, "v0.1.0", 2);
        tier_versions_page(&mut out, &mut r, "ra", 2);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "diff_since",
                "site_versions_page",
                "site_versions_page_warm"
            ]
        );
        for m in &out {
            assert!(m.median_ms >= 0.0, "{m:?}");
            assert!(m.runs >= 2, "{m:?}");
            assert!(spec_target(&m.op).is_some(), "{} has no target", m.op);
            assert!(spec_ceiling_ms(&m.op).is_none(), "{} has a ceiling", m.op);
        }
    }

    /// The dump ops run end to end on a small tree: the project is landed and closed, as in the
    /// tiers, and each op has a reported target and no spec ceiling.
    #[test]
    fn dlperf1_the_dump_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x646c_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        drop(r);
        let mut out = vec![];
        tier_dump(&mut out, &proj, dir.path(), "", 2);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, ["dump", "load"]);
        for m in &out {
            assert!(m.median_ms >= 0.0, "{m:?}");
            assert!(spec_target(&m.op).is_some(), "{} has no target", m.op);
            assert!(spec_ceiling_ms(&m.op).is_none(), "{} has a ceiling", m.op);
        }
        assert!(spec_target("load_50k").is_some());
    }

    /// Task 10: the three chain operations run on a small tree, in order, and report facts of
    /// what they moved. The test asserts no duration.
    #[test]
    fn hc10_chain_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x6863_3130);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        drop(r);
        let mut out = vec![];
        let facts = tier_dump_chain(&mut out, &proj, dir.path(), &fx.section, &fx.claim, "", 2);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, ["dump_increment", "load_chain", "load_chain_stop"]);
        for m in &out {
            assert!(spec_ceiling_ms(&m.op).is_none(), "{} has a ceiling", m.op);
        }
        let [inc, whole, stopped] = facts[..] else {
            panic!("one set of facts per operation: {facts:?}");
        };
        assert_eq!(inc.batches, CHAIN_INCREMENT_BATCHES as u64);
        assert!(inc.frames >= inc.batches && inc.read > 0 && inc.written > 0);
        assert_eq!((inc.carried, inc.carried_held), (0, 0));
        // the whole chain applies the removal itself; the stopped one holds it as carried spans
        assert!(whole.batches > stopped.batches && whole.written > 0);
        assert_eq!(whole.read, stopped.read);
        assert_eq!(whole.carried, 0);
        assert!(
            stopped.carried > 0 && stopped.carried_held > 0,
            "{stopped:?}"
        );
        assert!(proj.join(".rdy").is_dir());
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("dir").count(),
            1,
            "the copy, the dumps and the loaded stores are removed"
        );
    }

    /// Task 10 fix: an increment's read cost holds the predecessor checks. The envelope of the
    /// predecessor is read, and the marker of its end is found by a walk of its last segment from
    /// offset zero: both are counted, beside the new batches.
    #[test]
    fn hc10_increment_reads_count_the_predecessor_checks() {
        rdy_model::seed_ids_for_tests(0x6863_3131);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let full = dir.path().join("full.rdydump");
        let sum = r.read().dump(&full).expect("full dump");
        drop(r);
        rdy_model::unseed_ids_for_tests();
        let envelope = envelope_read_bytes(&full);
        assert!(envelope > 0 && envelope < 4096, "{envelope}");
        assert!(sum.end.offset > 0, "the full file ends after a batch");
        let checks = predecessor_check_bytes(&full, sum.end);
        assert_eq!(checks, envelope + sum.end.offset);
        // a predecessor that ends at the start of a segment has no marker walk to count
        let at_start = rdy_store::segment::Location {
            segment: sum.end.segment,
            offset: 0,
        };
        assert_eq!(predecessor_check_bytes(&full, at_start), envelope);
    }

    /// An increment's read cost also holds the walk that finds the marker of its own end: the
    /// segment of the end, read from offset zero up to the end.
    #[test]
    fn hc10_increment_reads_count_the_end_marker_walk() {
        rdy_model::seed_ids_for_tests(0x6863_3132);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let full = dir.path().join("full.rdydump");
        r.read().dump(&full).expect("full dump");
        write(
            &mut r,
            "work",
            json!([{"op": "create", "type": "doc", "fields": {"name": "more", "title": "More", "doc_type": "page"}}]),
        )
        .expect("a write after the full file");
        let inc = dir.path().join("inc.rdydump");
        let sum = r.read().dump_after_file(&full, &inc).expect("increment");
        drop(r);
        rdy_model::unseed_ids_for_tests();
        assert!(sum.end.offset > 0, "the increment ends after a batch");
        assert_eq!(
            increment_log_bytes(&proj, &full, &sum),
            log_span_bytes(&proj, sum.base, sum.end)
                + predecessor_check_bytes(&full, sum.base)
                + sum.end.offset
        );
    }

    /// Task 10: both runners register the chain operations, after the dump operations.
    #[test]
    fn hc10_workload_wires_typical_and_large_chain_ops() {
        let src = include_str!("perf.rs");
        let typical = src.find("pub fn run_workload(").expect("run_workload");
        let typical = &src[typical..typical + src[typical..].find("\n}\n").expect("its end")];
        let dump = typical
            .find("tier_dump(&mut out, &proj, dir.path(), \"\", 5);")
            .expect("tier_dump");
        let chain = typical
            .find("tier_dump_chain(&mut out, &proj, dir.path(), &fx.section, &fx.claim, \"\", 5);")
            .expect("the typical tier runs the chain operations");
        assert!(dump < chain);
        let large = src.find("fn run_large_tier(").expect("run_large_tier");
        let large = &src[large..large + src[large..].find("\n}\n").expect("its end")];
        assert!(
            large.contains(
                "tier_dump_chain(&mut out, &proj, parent, &fx.section, &fx.claim, sfx, 3);"
            ),
            "the large tier runs the chain operations"
        );
    }

    /// Task 10: the chain operations are reported, with no spec target, in both tiers.
    #[test]
    fn hc10_chain_ops_are_reported_without_spec_targets() {
        for (op, target) in [
            (
                "dump_increment",
                "no spec target: export 100 sealed batches after a full dump (reported)",
            ),
            (
                "load_chain",
                "no spec target: validate and load a full dump and two increments (reported)",
            ),
            (
                "load_chain_stop",
                "no spec target: load a chain before removal with carried records (reported)",
            ),
        ] {
            assert_eq!(spec_target(op).as_deref(), Some(target));
            assert_eq!(
                spec_target(&format!("{op}_50k")).as_deref(),
                Some(format!("{target}{LARGE_TIER_NOTE}").as_str())
            );
            assert_eq!(spec_ceiling_ms(op), None);
        }
    }

    /// A landed, closed small tree for the redaction tier: its project path and the first claim.
    fn rdx16_small_tree(dir: &std::path::Path) -> (std::path::PathBuf, BlockId) {
        let proj = dir.join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let claim = fixture(&r, &docs).claim;
        drop(r);
        (proj, claim)
    }

    /// The segment files of a project with the hash of each, and the length of the log.
    fn rdx16_segments(proj: &std::path::Path) -> (BTreeMap<String, Hash>, u64) {
        let mut out = BTreeMap::new();
        let mut len = 0;
        for e in std::fs::read_dir(proj.join(".rdy/store/segments")).expect("segments") {
            let p = e.expect("entry").path();
            let bytes = std::fs::read(&p).expect("read a segment");
            len += bytes.len() as u64;
            out.insert(
                p.file_name().expect("name").to_string_lossy().into_owned(),
                Hash::of(&bytes),
            );
        }
        (out, len)
    }

    const RDX16_OPS: [&str; 4] = [
        "redaction_report",
        "redaction_land",
        "redaction_open",
        "redaction_dump",
    ];

    /// Task 16: the four redaction operations exist in both runners under their names, run at
    /// least once, and carry no spec ceiling. The test asserts no duration.
    #[test]
    fn rdx16_redaction_ops_are_reported() {
        rdy_model::seed_ids_for_tests(0x7264_7831);
        let dir = tempfile::tempdir().expect("tempdir");
        let (proj, claim) = rdx16_small_tree(dir.path());
        for sfx in ["", LARGE_SUFFIX] {
            let mut out = vec![];
            tier_redaction(&mut out, &proj, dir.path(), &claim, sfx, 2);
            let names: Vec<String> = out.iter().map(|m| m.op.clone()).collect();
            let want: Vec<String> = RDX16_OPS.iter().map(|o| format!("{o}{sfx}")).collect();
            assert_eq!(names, want);
            for m in &out {
                assert!(m.runs >= 2, "{m:?}");
                assert!(spec_ceiling_ms(&m.op).is_none(), "{} has a ceiling", m.op);
                assert!(spec_target(&m.op).is_some(), "{} has no target", m.op);
            }
        }
        rdy_model::unseed_ids_for_tests();
        // both runners call the tier with their own suffix and run count
        let src = include_str!("perf.rs");
        let body = |name: &str| {
            let from = src.find(name).unwrap_or_else(|| panic!("{name}"));
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(
            body("pub fn run_workload(")
                .contains("tier_redaction(&mut out, &proj, dir.path(), &fx.claim, \"\", 5);")
        );
        assert!(
            body("fn run_large_tier(")
                .contains("tier_redaction(&mut out, &proj, parent, &fx.claim, sfx, 3);")
        );
    }

    /// Task 16 fix 1: the scanned-frame count uses the scanner's domain, batch markers included.
    /// The tree is landed, so its log holds committed batches: the count exceeds the verify
    /// report's data-frame count by at least one marker per batch, and agrees with the report.
    #[test]
    fn rdx16_scanned_frames_count_batch_markers() {
        rdy_model::seed_ids_for_tests(0x7264_7833);
        let dir = tempfile::tempdir().expect("tempdir");
        let (proj, claim) = rdx16_small_tree(dir.path());
        let r = Rdy::open(&proj).expect("open");
        let data = r.store().verify_report().expect("verify").frames as u64;
        let scanned = scan_frame_count(&r);
        let input = rdy_engine::redaction::RedactInput {
            targets: vec![claim.to_string()],
            reason_class: "secret".to_string(),
            reason: "perf".to_string(),
            dry_run: false,
        };
        r.read().redaction_report(&input).expect("report");
        rdy_model::unseed_ids_for_tests();
        assert!(scanned > data, "markers are counted: {scanned} vs {data}");
    }

    /// Task 16: the tier erases content only in copies it makes and removes: the source project's
    /// segment hashes and log length stay, and nothing is left in the parent directory.
    #[test]
    fn rdx16_redaction_ops_use_isolated_projects() {
        rdy_model::seed_ids_for_tests(0x7264_7832);
        let dir = tempfile::tempdir().expect("tempdir");
        let (proj, claim) = rdx16_small_tree(dir.path());
        let before = rdx16_segments(&proj);
        let entries = |d: &std::path::Path| {
            let mut v: Vec<_> = std::fs::read_dir(d)
                .expect("read_dir")
                .map(|e| e.expect("entry").file_name())
                .collect();
            v.sort();
            v
        };
        let tree_before = entries(dir.path());
        let mut out = vec![];
        tier_redaction(&mut out, &proj, dir.path(), &claim, "", 2);
        rdy_model::unseed_ids_for_tests();
        assert_eq!(out.len(), 4);
        assert_eq!(rdx16_segments(&proj), before, "the source log is unchanged");
        assert_eq!(entries(dir.path()), tree_before, "no copy is left behind");
        // the claim still reads in the source project
        let r = Rdy::open(&proj).expect("open the source");
        let b = r.read().block(&Scope::Canon, &claim).expect("claim");
        assert_ne!(b.body, "Content removed.");
    }

    /// Task 16: the operations are information only (D-PACK3, O14): no ceiling and the exact
    /// target texts in operation order.
    #[test]
    fn rdx16_reported_ops_have_no_correctness_time_limit() {
        let texts = [
            "no spec target: the complete redaction report (reported)",
            "no spec target: approved removal through durable completion (reported)",
            "no spec target: open a store after content removal (reported)",
            "no spec target: dump with removed payload records (reported)",
        ];
        for (op, text) in RDX16_OPS.iter().zip(texts) {
            let large = format!("{op}{LARGE_SUFFIX}");
            for name in [op.to_string(), large] {
                // the large tier's name carries the shared large-tier note after the same text
                let want = if name.ends_with(LARGE_SUFFIX) {
                    format!("{text}{LARGE_TIER_NOTE}")
                } else {
                    text.to_string()
                };
                assert_eq!(spec_target(&name), Some(want), "{name}");
                assert_eq!(spec_ceiling_ms(&name), None, "{name}");
            }
        }
    }

    const SIG10_OPS: [&str; 3] = ["signature_check", "signature_check_sk", "signature_lookup"];

    /// Task 10: the three signature ops exist in both runners under their names, run at least
    /// once, check valid fixed vectors, and carry no ceiling. The test
    /// asserts no duration (D-PACK3): the cost of the pure check is reported, not bounded.
    #[test]
    fn sig10_the_signature_ops_are_reported_without_ceilings() {
        // the fixed vectors are valid: signed, covered and trusted; only the sk vector reports
        // the authenticated presence bit
        for (sk, presence) in [(false, "absent"), (true, "present")] {
            let v = crate::signing::vector(sk);
            let c =
                rdy_engine::signature_check::check_signature(&v.record, &v.context, Some(&v.trust));
            assert_eq!(
                (c.signed.as_str(), c.statement.as_str(), c.trust.as_str()),
                ("valid", "match", "trusted"),
                "sk {sk}: {c:?}"
            );
            assert_eq!((c.code.as_deref(), c.presence.as_str()), (None, presence));
            assert_eq!(
                c.key_type.as_deref(),
                Some(if sk {
                    "sk-ssh-ed25519@openssh.com"
                } else {
                    "ssh-ed25519"
                })
            );
            assert!(c.warnings.is_empty(), "{c:?}");
        }
        rdy_model::seed_ids_for_tests(0x7369_6731);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        drop(r);
        let before = rdx16_segments(&proj);
        for sfx in ["", LARGE_SUFFIX] {
            let mut out = vec![];
            tier_signatures(&mut out, &proj, dir.path(), sfx, 3);
            let names: Vec<String> = out.iter().map(|m| m.op.clone()).collect();
            let want: Vec<String> = SIG10_OPS.iter().map(|o| format!("{o}{sfx}")).collect();
            assert_eq!(names, want);
            for m in &out {
                assert!(m.runs >= 3, "{m:?}");
                assert_eq!(spec_ceiling_ms(&m.op), None, "{} has a ceiling", m.op);
                let target = spec_target(&m.op).unwrap_or_else(|| panic!("{} has no target", m.op));
                assert!(target.starts_with("no spec target: "), "{target}");
                assert!(target.contains("reported; no ceiling"), "{target}");
                assert_eq!(
                    target.contains(LARGE_TIER_NOTE),
                    !sfx.is_empty(),
                    "{target}"
                );
            }
        }
        rdy_model::unseed_ids_for_tests();
        assert_eq!(rdx16_segments(&proj), before, "the source log is unchanged");
        // both runners call the tier with their own suffix and the shared run count
        let src = include_str!("perf.rs");
        let body = |name: &str| {
            let from = src.find(name).unwrap_or_else(|| panic!("{name}"));
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(
            body("pub fn run_workload(")
                .contains("tier_signatures(&mut out, &proj, dir.path(), \"\", SIGNATURE_RUNS);")
        );
        assert!(
            body("fn run_large_tier(")
                .contains("tier_signatures(&mut out, &proj, parent, sfx, SIGNATURE_RUNS);")
        );
    }

    /// The export and clone ops run end to end on a small tree: the project is landed and closed,
    /// as in the tiers, and each op has a reported target and no spec ceiling.
    #[test]
    fn ecperf1_the_export_and_clone_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x6563_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        drop(r);
        let mut out = vec![];
        tier_export(&mut out, &proj, dir.path(), 2);
        tier_clone(&mut out, &proj, dir.path(), "", 2);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, ["export_md", "export_html", "export_pdf", "clone"]);
        for m in &out {
            assert!(m.median_ms >= 0.0, "{m:?}");
            assert!(spec_target(&m.op).is_some(), "{} has no target", m.op);
            assert!(spec_ceiling_ms(&m.op).is_none(), "{} has a ceiling", m.op);
        }
        assert!(spec_target("clone_50k").is_some());
        // nothing is left behind: each op removes its output outside the timer
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("p")]);
    }

    /// Task 11: the publication ops (D-0VCQ5, D-5CVWB, F4): exactly six, with the exact target
    /// texts in operation order and no ceiling.
    #[test]
    fn pub11_perf_operations_have_closed_targets() {
        let want = [
            (
                "publication_resolve",
                "no spec target: resolve a profile and check its references (reported)",
            ),
            (
                "publication_diff",
                "no spec target: compare two resolved selections (reported)",
            ),
            (
                "render_profile",
                "no spec figure; compared at 2x the class baseline (D-PACK3): build and write a selected static site",
            ),
            (
                "export_profile_md",
                "no spec target: print selected docs as Markdown (reported)",
            ),
            (
                "export_profile_html",
                "no spec target: print selected docs as HTML (reported)",
            ),
            (
                "export_profile_pdf",
                "no spec target: print selected docs as PDF (reported)",
            ),
        ];
        for (op, text) in want {
            assert_eq!(spec_target(op).as_deref(), Some(text), "{op}");
            assert_eq!(spec_ceiling_ms(op), None, "{op} has a ceiling");
        }
    }

    /// Task 11: the publication ops run end to end on a small tree with two runs. The checks are
    /// on results, order and cleanup: no duration is asserted.
    #[test]
    fn pub11_perf_operations_run_on_a_small_fixture() {
        rdy_model::seed_ids_for_tests(0x7075_6231);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        drop(r);
        let mut out = vec![];
        tier_publication(&mut out, &proj, dir.path(), 2);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "publication_resolve",
                "publication_diff",
                "render_profile",
                "export_profile_md",
                "export_profile_html",
                "export_profile_pdf"
            ]
        );
        for m in &out {
            assert_eq!(m.runs, 2, "{m:?}");
        }
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("p")]);
    }

    /// The reported operations of Task 16, in order, with their exact target texts.
    const HPB16_TARGETS: [(&str, &str); 5] = [
        (
            "publication_manifest",
            "no spec target: hash a publication manifest (reported)",
        ),
        (
            "render_stream_site",
            "no spec figure; compared at 2x the class baseline (D-PACK3): render a site from a tag stream",
        ),
        (
            "render_stream_markdown",
            "no spec figure; compared at 2x the class baseline (D-PACK3): render Markdown from a tag stream",
        ),
        (
            "render_stream_techdocs",
            "no spec figure; compared at 2x the class baseline (D-PACK3): render TechDocs from a tag stream",
        ),
        (
            "render_one_page",
            "no spec figure; compared at 2x the class baseline (D-PACK3): render one publication page",
        ),
    ];

    /// Task 16: the stream-render and recipe operations (hub tb-G28CM, core tb-A4DAV): exactly
    /// five, with the exact target texts in operation order, in both tiers, and no ceiling.
    #[test]
    fn hpb16_operations_have_closed_targets() {
        assert_eq!(PUBLICATION_COST_OPS.len(), HPB16_TARGETS.len());
        for (op, (name, text)) in PUBLICATION_COST_OPS.iter().zip(HPB16_TARGETS) {
            assert_eq!(*op, name);
            let large = format!("{op}{LARGE_SUFFIX}");
            assert_eq!(spec_target(op).as_deref(), Some(text), "{op}");
            // the large tier's name carries the shared large-tier note after the same text
            assert_eq!(
                spec_target(&large),
                Some(format!("{text}{LARGE_TIER_NOTE}")),
                "{large}"
            );
            for name in [op.to_string(), large] {
                assert_eq!(spec_ceiling_ms(&name), None, "{name} has a ceiling");
            }
        }
    }

    /// Task 16: the operations run end to end on a small fixture with two runs. The checks are on
    /// results, order, output equality, file counts and cleanup: no duration is asserted.
    #[test]
    fn hpb16_operations_run_on_a_small_fixture() {
        rdy_model::seed_ids_for_tests(0x6870_6231);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        drop(r);
        for sfx in ["", LARGE_SUFFIX] {
            let (measures, costs) = publication_costs(&proj, dir.path(), sfx, 2);
            let names: Vec<String> = measures.iter().map(|m| m.op.clone()).collect();
            let want: Vec<String> = PUBLICATION_COST_OPS
                .iter()
                .map(|o| format!("{o}{sfx}"))
                .collect();
            assert_eq!(names, want);
            for m in &measures {
                assert_eq!(m.runs, 2, "{m:?}");
            }
            let cost_names: Vec<String> = costs.iter().map(|c| c.op.clone()).collect();
            assert_eq!(cost_names, want);
            for c in &costs {
                assert!(c.files > 0 && c.bytes > 0, "{c:?}");
            }
            // the site the stream process renders is the site the manifest hash covers
            assert_eq!(costs[0].hash, costs[1].hash, "site from a stream");
            assert_eq!(costs[0].files, costs[1].files);
            assert_eq!(costs[0].bytes, costs[1].bytes);
            // the prints differ from the site and from each other in layout, not in input
            assert_ne!(costs[2].hash, costs[1].hash);
            assert_ne!(costs[3].hash, costs[2].hash);
            // one page is a page and its assets, not a site
            assert!(costs[4].files < costs[1].files, "{:?}", costs[4]);
            // the same fixture again gives the same facts
            let (_, again) = publication_costs(&proj, dir.path(), sfx, 2);
            assert_eq!(again, costs, "a second run of the tier");
        }
        rdy_model::unseed_ids_for_tests();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("p")]);
    }

    /// Task 16: both workloads call the tier with their own suffix and run count.
    #[test]
    fn hpb16_both_workloads_call_the_new_tier() {
        let src = include_str!("perf.rs");
        let body = |name: &str| {
            let from = src.find(name).unwrap_or_else(|| panic!("{name}"));
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(
            body("pub fn run_workload(")
                .contains("tier_publication_costs(&mut out, &proj, dir.path(), \"\", 5);")
        );
        assert!(
            body("fn run_large_tier(")
                .contains("tier_publication_costs(&mut out, &proj, parent, sfx, 3);")
        );
    }

    /// Task 15: the five change-plan ops reach every plan operation on a small tree. The checks
    /// are on names, run counts, fixture counts and semantic outcomes: no duration is asserted.
    #[test]
    fn cp15_small_tree_reaches_every_plan_operation() {
        assert_eq!(PLAN_N, 300);
        rdy_model::seed_ids_for_tests(0x6370_3135);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        drop(r);
        for sfx in ["", LARGE_SUFFIX] {
            let mut out = vec![];
            let n = 4;
            let facts = tier_change_plan(&mut out, &proj, dir.path(), sfx, &spv11_runs(), 2, n);
            let names: Vec<String> = out.iter().map(|m| m.op.clone()).collect();
            let want: Vec<String> = PLAN_OPS.iter().map(|o| format!("{o}{sfx}")).collect();
            assert_eq!(names, want);
            for m in &out {
                assert_eq!(m.runs, 2, "{m:?}");
            }
            // n confirm items and one code item, n answers, n + 1 sealed items, n re-affirmed
            // decisions, n changed reflects blocks that name the one matched file
            assert_eq!(
                facts,
                PlanFacts {
                    items: n + 1,
                    code_files: 1,
                    answers: n,
                    sealed: n + 1,
                    members: n,
                    reflects: n,
                    matched_files: 1,
                }
            );
        }
        rdy_model::unseed_ids_for_tests();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("p")]);
    }

    /// Task 15: all ten names are recorded with no spec target and no ceiling (the baseline is not asserted: it may be updated later).
    #[test]
    fn cp15_plan_operations_are_recorded_without_a_target() {
        for op in PLAN_OPS {
            let large = format!("{op}{LARGE_SUFFIX}");
            let text = spec_target(op).unwrap_or_else(|| panic!("{op}"));
            assert!(
                text.starts_with("recorded, no spec target: "),
                "{op}: {text}"
            );
            assert_eq!(
                spec_target(&large),
                Some(format!("{text}{LARGE_TIER_NOTE}")),
                "{large}"
            );
            for name in [op.to_string(), large] {
                assert_eq!(spec_ceiling_ms(&name), None, "{name} has a ceiling");
            }
        }
    }

    /// Task 15: both workloads call the tier with their own suffix and run counts.
    #[test]
    fn cp15_both_workloads_call_the_plan_tier() {
        let src = include_str!("perf.rs");
        let body = |name: &str| {
            let from = src.find(name).unwrap_or_else(|| panic!("{name}"));
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        let typical = body("pub fn run_workload(")
            .replace(['\n', ' '], "")
            .replace(",)", ")");
        assert!(
            typical.contains(
                "tier_change_plan(&mutout,&proj,dir.path(),\"\",&TYPICAL_RUNS,5,PLAN_N);"
            )
        );
        assert!(
            body("fn run_large_tier(").contains(
                "tier_change_plan(&mut out, &proj, parent, sfx, &LARGE_RUNS, 3, PLAN_N);"
            )
        );
    }

    /// The runs of a tiny profile fixture: two samples everywhere.
    fn spv11_runs() -> Runs {
        Runs {
            write: 2,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        }
    }

    /// Task 11: the five profile ops have unique names with the tier's suffix, in the order of
    /// [`SITE_PROFILE_OPS`], run once each on a small fixture, and report the three fixture
    /// facts. The checks are on names, sample counts, selected counts and nonempty output: no
    /// duration is asserted.
    #[test]
    fn spv11_profile_ops_have_unique_names_and_measured_work() {
        rdy_model::seed_ids_for_tests(0x7370_7631);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        r.tag(&approver(), "v0.1.0", None, None).expect("tag");
        let fx = fixture(&r, &docs);
        drop(r);
        let runs = spv11_runs();
        for sfx in ["", LARGE_SUFFIX] {
            let (measures, facts) = site_profiles(&proj, dir.path(), &fx, sfx, 2, &runs);
            let names: Vec<String> = measures.iter().map(|m| m.op.clone()).collect();
            let want: Vec<String> = SITE_PROFILE_OPS
                .iter()
                .map(|o| format!("{o}{sfx}"))
                .collect();
            assert_eq!(names, want);
            let unique: BTreeSet<&String> = names.iter().collect();
            assert_eq!(unique.len(), SITE_PROFILE_OPS.len(), "names are unique");
            let counts: Vec<usize> = measures.iter().map(|m| m.runs).collect();
            assert_eq!(counts, [2, 2, 2, SITE_PROFILE_GET_RUNS, runs.write]);
            // the edited doc and half of the others are selected
            assert!(facts.selected_docs >= 2, "{facts:?}");
            assert!(facts.rendered_bytes > 0, "{facts:?}");
            // the rendered review counts the claim's edit, the doc that leaves and the doc
            // that enters (a page and its content each), and not the decision the proposal
            // adds under the edited section (the block diff has one more entry)
            assert_eq!(facts.review_blocks, 29, "{facts:?}");
            // the same fixture again selects and reviews the same (page bytes carry dates)
            let (_, again) = site_profiles(&proj, dir.path(), &fx, sfx, 2, &runs);
            assert_eq!(again.selected_docs, facts.selected_docs);
            assert_eq!(again.review_blocks, facts.review_blocks);
        }
        rdy_model::unseed_ids_for_tests();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("p")]);
    }

    /// Task 11: the five ops are reported with no ceiling, in both tiers,
    /// and each target text says which setup work stays outside its sample.
    #[test]
    fn spv11_profile_ops_are_reported_without_a_ceiling() {
        assert_eq!(
            SITE_PROFILE_OPS,
            [
                "site_profile_build",
                "site_profile_review",
                "site_profile_menu",
                "site_profile_get_page",
                "site_profile_event_after_land"
            ]
        );
        for op in SITE_PROFILE_OPS {
            let large = format!("{op}{LARGE_SUFFIX}");
            let text = spec_target(op).unwrap_or_else(|| panic!("{op} has no target"));
            assert!(text.starts_with("no spec target: "), "{op}: {text}");
            assert!(text.contains("(reported)"), "{op}: {text}");
            assert_eq!(
                spec_target(&large),
                Some(format!("{text}{LARGE_TIER_NOTE}")),
                "{large}"
            );
            for name in [op.to_string(), large] {
                assert_eq!(spec_ceiling_ms(&name), None, "{name} has a ceiling");
            }
        }
    }

    /// Task 11: the ordinary and the large runner each call the tier once, with their own suffix
    /// and sample counts (five and three build/menu samples, the tier's event runs).
    #[test]
    fn spv11_profile_ops_join_both_workload_tiers() {
        let src = include_str!("perf.rs");
        let body = |name: &str| {
            let from = src.find(name).unwrap_or_else(|| panic!("{name}"));
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        let typical = body("pub fn run_workload(");
        let call = "tier_site_profiles(&mut out, &proj, dir.path(), &fx, \"\", 5, &TYPICAL_RUNS);";
        assert_eq!(typical.matches("tier_site_profiles(").count(), 1);
        assert!(typical.contains(call));
        let large = body("fn run_large_tier(");
        let call = "tier_site_profiles(&mut out, &proj, parent, &fx, sfx, 3, &LARGE_RUNS);";
        assert_eq!(large.matches("tier_site_profiles(").count(), 1);
        assert!(large.contains(call));
        // the helper names its five ops through the constant, once each, with the tier's suffix
        let helper = body("fn site_profiles(");
        for i in 0..SITE_PROFILE_OPS.len() {
            assert_eq!(
                helper.matches(&format!("&name({i})")).count(),
                1,
                "op {i} is measured once"
            );
        }
        assert!(helper.contains("format!(\"{}{sfx}\", SITE_PROFILE_OPS[i])"));
    }

    /// Task 11 fix round 1: the event sample starts after the synchronous landing returned (the
    /// writer has sealed, built, published and replied), never inside the writer's closure.
    #[test]
    fn spv11_event_sample_starts_after_the_writer_returns() {
        let src = include_str!("perf.rs");
        let from = src.find("fn site_profiles(").expect("the helper");
        let helper = &src[from..from + src[from..].find("\n}\n").expect("its end")];
        let at = helper.find("&name(4)").expect("the event op");
        let sample = &helper[at..];
        let landed = sample.find("edit_claim_on_writer(").expect("the landing");
        let started = sample.find("Instant::now()").expect("the timer");
        let received = sample.find("await_reload(").expect("the event");
        assert!(landed < started && started < received, "{sample}");
    }

    /// The intake ops run end to end on a small tree with two proposals, and each has a reported
    /// target and no spec ceiling.
    #[test]
    fn diperf1_the_intake_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x6469_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let mut out = vec![];
        tier_intake(&mut out, &mut r, "", 2);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, ["pending", "answer_later"]);
        for m in &out {
            assert!(m.median_ms >= 0.0, "{m:?}");
            assert!(spec_target(&m.op).is_some(), "{} has no target", m.op);
            assert!(spec_ceiling_ms(&m.op).is_none(), "{} has a ceiling", m.op);
        }
        assert!(spec_target("pending_50k").is_some());
    }

    /// Final review M11 (minors item 27): `run_workload` runs the M2g ops, so taking the wiring
    /// out fails a test. Both tiers render cold after their warm render.
    #[test]
    fn sgperf1_run_workload_runs_the_m2g_ops() {
        let src = include_str!("perf.rs");
        let from = src.find("pub fn run_workload(").expect("run_workload");
        let body = &src[from..from + src[from..].find("\n}\n").expect("its end")];
        let at = |call: &str| {
            body.find(call)
                .unwrap_or_else(|| panic!("run_workload does not call {call}"))
        };
        assert!(
            at("tier_views(&mut out, &mut r, &fx, \"\", &TYPICAL_RUNS);")
                < at("tier_invariants(&mut out, &r, TYPICAL_RUNS.read);"),
            "the checker runs after the view ops"
        );
        at("tier_intake(&mut out, &mut r, \"\", TYPICAL_RUNS.view_ops);");
        at("out.extend(daemon_clients_ops(&proj, dir.path(), TYPICAL_RUNS.write));");
        at("tier_render_cold(&mut out, &proj, dir.path(), \"\", 5);");
        at("tier_dump(&mut out, &proj, dir.path(), \"\", 5);");
        at("tier_export(&mut out, &proj, dir.path(), 5);");
        at("tier_clone(&mut out, &proj, dir.path(), \"\", 5);");
        at("tier_publication(&mut out, &proj, dir.path(), 5);");
        at("tier_signatures(&mut out, &proj, dir.path(), \"\", SIGNATURE_RUNS);");
        let typical = body.replace(['\n', ' '], "").replace(",)", ")");
        assert!(
            typical.contains(
                "tier_change_plan(&mutout,&proj,dir.path(),\"\",&TYPICAL_RUNS,5,PLAN_N);"
            )
        );
        let large = src.find("fn run_large_tier(").expect("run_large_tier");
        let large = &src[large..large + src[large..].find("\n}\n").expect("its end")];
        assert!(large.contains("tier_render_cold(&mut out, &proj, parent, sfx, 3);"));
        assert!(large.contains("tier_dump(&mut out, &proj, parent, sfx, 3);"));
        assert!(large.contains("tier_clone(&mut out, &proj, parent, sfx, 3);"));
        assert!(large.contains("tier_signatures(&mut out, &proj, parent, sfx, SIGNATURE_RUNS);"));
        assert!(
            large.contains(
                "tier_change_plan(&mut out, &proj, parent, sfx, &LARGE_RUNS, 3, PLAN_N);"
            )
        );
        assert!(large.contains("tier_intake(&mut out, &mut r, sfx, LARGE_RUNS.view_ops);"));
        at("tier_m3a(&mut out, dir.path(), \"\", TYPICAL_RUNS.landing, &M3A_TYPICAL);");
        assert!(large.contains("tier_m3a(&mut out, parent, sfx, LARGE_RUNS.landing, &M3A_LARGE);"));
    }

    /// Task 15 (tb-A4DAV): the nine reported operations have their names, in the typical tier,
    /// and the 10,000-block cases again in the large tier under the `_50k` suffix. Each states
    /// a target text (recorded, none enforced), and the ones that write are fsync-bound.
    #[test]
    fn ok15_perf_names_are_complete() {
        let mut names: Vec<String> = vec![];
        for n in M3A_TYPICAL.replay {
            names.push(format!("m3a_replay_{n}"));
        }
        for prefix in [
            "m3a_landing_ties",
            "m3a_read_only_reindex",
            "m3a_upgrade_backup",
        ] {
            for n in M3A_TYPICAL.blocks {
                names.push(format!("{prefix}_{n}"));
            }
        }
        assert_eq!(
            names, M3A_OPS,
            "the typical tier measures the nine operations"
        );
        assert_eq!(
            (M3A_LARGE.replay, M3A_LARGE.blocks),
            (&[][..], &[10_000][..]),
            "the large tier repeats the 10,000-block cases only"
        );
        for op in M3A_OPS {
            let text = spec_target(op).unwrap_or_else(|| panic!("{op} has no target text"));
            assert!(text.starts_with("recorded, no spec target"), "{op}: {text}");
            assert_eq!(spec_ceiling_ms(op), None, "{op} has no ceiling");
            let writes = !op.starts_with("m3a_read_only_");
            assert_eq!(fsync_bound(op), writes, "{op}");
            if op.ends_with("_10000") {
                let large = spec_target(&format!("{op}{LARGE_SUFFIX}")).expect("a large target");
                assert!(
                    large.contains(&text) && large.contains(LARGE_TIER_NOTE),
                    "{large}"
                );
            }
        }
        assert_eq!(
            M3A_OPS.iter().collect::<BTreeSet<_>>().len(),
            9,
            "nine distinct names"
        );
    }

    /// Task 15: the full-size typical tier runs all nine operations once each. Not part of the
    /// fast gate: it builds canons of 10,000 claims. No timing is asserted.
    #[test]
    #[ignore = "builds the 10,000-claim fixtures; run with --ignored"]
    fn ok15_full_size_m3a_ops_run() {
        rdy_model::seed_ids_for_tests(0x6f6b_3136);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = vec![];
        let facts = tier_m3a(&mut out, dir.path(), "", 1, &M3A_TYPICAL);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, M3A_OPS);
        assert_eq!(facts.len(), 9);
        assert_eq!(
            facts[2].extra("conflicts"),
            500,
            "half of 1000 sources conflict"
        );
        for m in &out {
            eprintln!("{}: median {:.3} ms", m.op, m.median_ms);
        }
    }

    /// Task 15: both runners call the M3a tier with their own sizes and sample counts.
    #[test]
    fn ok15_perf_workload_invokes_m3a_tiers() {
        let src = include_str!("perf.rs");
        let body = |head: &str| {
            let from = src.find(head).unwrap_or_else(|| panic!("{head}"));
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        let typical = body("pub fn run_workload(");
        assert_eq!(typical.matches("tier_m3a(").count(), 1);
        assert!(
            typical.contains(
                "tier_m3a(&mut out, dir.path(), \"\", TYPICAL_RUNS.landing, &M3A_TYPICAL);"
            )
        );
        let large = body("fn run_large_tier(");
        assert_eq!(large.matches("tier_m3a(").count(), 1);
        assert!(large.contains("tier_m3a(&mut out, parent, sfx, LARGE_RUNS.landing, &M3A_LARGE);"));
    }

    /// Task 15: reduced fixtures run each operation for real, with no timing assertion: the
    /// replay maps every source to its own new change and conflicts on the diverged half, the
    /// landing leaves two distinct order keys, the read-only open leaves every source byte as it
    /// was, and the upgrade leaves one receipt and a backup. The large tier's names carry `_50k`.
    #[test]
    fn ok15_small_perf_fixtures_do_real_work() {
        const SMALL: M3aSizes = M3aSizes {
            replay: &[1, 4],
            blocks: &[3],
        };
        rdy_model::seed_ids_for_tests(0x6f6b_3135);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = vec![];
        let facts = tier_m3a(&mut out, dir.path(), "", 2, &SMALL);
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "m3a_replay_1",
                "m3a_replay_4",
                "m3a_landing_ties_3",
                "m3a_read_only_reindex_3",
                "m3a_upgrade_backup_3"
            ]
        );
        assert!(out.iter().all(|m| m.runs == 2 && m.median_ms >= 0.0));
        for (f, n) in facts[..2].iter().zip([1, 4]) {
            assert_eq!((f.sources, f.ops, f.blocks), (n, n, n), "{f:?}");
            assert_eq!(
                f.extra("mapped"),
                n as u64,
                "each source maps to a new change"
            );
            assert_eq!(
                f.extra("conflicts"),
                (n / 2) as u64,
                "the diverged half conflicts"
            );
            assert!(f.bytes > 0 && f.objects > 0, "{f:?}");
        }
        assert_eq!(facts[2].extra("distinct_keys"), 2, "{:?}", facts[2]);
        assert_eq!(
            facts[3].extra("source_bytes_unchanged"),
            1,
            "{:?}",
            facts[3]
        );
        assert!(facts[3].bytes > 0 && facts[3].objects > 0, "{:?}", facts[3]);
        assert_eq!(facts[4].extra("receipts"), 1, "{:?}", facts[4]);
        assert!(facts[4].extra("backup_bytes") > 0, "{:?}", facts[4]);
        assert_eq!(facts[4].sources, 1, "one metadata step");
        // the fixtures and their copies are gone
        assert_eq!(std::fs::read_dir(dir.path()).expect("read_dir").count(), 0);
        // the large tier's shape: the suffix on every name
        let mut large = vec![];
        let sizes = M3aSizes {
            replay: &[],
            blocks: &[3],
        };
        tier_m3a(&mut large, dir.path(), LARGE_SUFFIX, 2, &sizes);
        let names: Vec<&str> = large.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "m3a_landing_ties_3_50k",
                "m3a_read_only_reindex_3_50k",
                "m3a_upgrade_backup_3_50k"
            ]
        );
        rdy_model::unseed_ids_for_tests();
    }

    /// Final review M2 (minors item 34): `render_cold` renders on a fresh handle, so each run
    /// finds canon's tensions for the disagreements page; `render` finds them once. Neither
    /// builds a whole tension set: the page reads canon only (render_50k fix).
    #[test]
    fn sgperf1_render_cold_reads_canon_tensions_in_each_run() {
        rdy_model::seed_ids_for_tests(0x7367_7067);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let mut out = vec![];
        let builds = rdy_engine::tensions::set::full_builds;
        let runs = rdy_engine::tensions::set::canon_part_runs;
        // a fresh state: the land above built its set in this one
        let r = {
            drop(r);
            Rdy::open(&proj).expect("reopen")
        };
        let (before, before_runs) = (builds(), runs());
        tier_render(&mut out, &r, dir.path(), "", 3);
        let (warm, warm_runs) = (builds() - before, runs() - before_runs);
        let end = r.store().log_end();
        drop(r);
        let (before, before_runs) = (builds(), runs());
        tier_render_cold(&mut out, &proj, dir.path(), "", 3);
        let (cold, cold_runs) = (builds() - before, runs() - before_runs);
        // the cold renders log nothing, so the ops after them read the project as before
        let r = Rdy::open(&proj).expect("reopen");
        assert_eq!(r.store().log_end(), end, "a cold render wrote to the log");
        drop(r);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(names, ["render", "render_cold"]);
        assert_eq!(warm, 0, "the warm render builds no whole set");
        assert_eq!(cold, 0, "a cold render builds no whole set");
        assert!(
            warm_runs <= 1,
            "the warm render finds canon's part at most once: {warm_runs}"
        );
        assert_eq!(cold_runs, 3, "each cold render finds canon's part");
        assert!(spec_target("render_cold").is_some_and(|t| t.contains("fresh handle")));
        assert!(!fsync_bound("render_cold"));
    }

    /// The tension ops run end to end on a small tree (n and the citing claims scaled down), after
    /// the in-flight ops, as the tiers run them.
    #[test]
    fn d2perf1_the_tension_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        let mut inflight = vec![];
        tier_inflight(&mut inflight, &mut r, &fx, "", &runs, 40);
        let mut out = vec![];
        tier_tensions(&mut out, &mut r, &fx, "", &runs, 40, 10);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "tension_carry_1k",
                "tension_log_close_50_1k",
                "tension_on_change_1k",
                "tension_on_change_delete_1k",
                "tension_on_change_view_op_1k",
                "tensions_full_1k",
                "tensions_canon",
                "gate_tensions_1k",
                "tension_value_1k",
                "tension_drift_1k",
                "tensions_canon_drift",
                "tensions_canon_drift_deep"
            ]
        );
        assert!(r.read().tensions().expect("tensions").len() >= 10);
    }

    /// The site ops run end to end on a small tree, on a daemon over a copy of it (ledger F4: their
    /// targets are proposed and reported, so none is a spec ceiling).
    #[test]
    fn lsperf1_the_site_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x6c73_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 2,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        let mut out = vec![];
        tier_site_build(&mut out, &r, "", 2);
        drop(r);
        out.extend(site_ops(&proj, dir.path(), &docs, &fx, "", &runs));
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "site_build_live",
                "site_event_after_land",
                "site_event_after_view_write",
                "site_fanout_32",
                "site_get_page"
            ]
        );
        for m in &out {
            assert!(m.median_ms >= 0.0, "{m:?}");
            assert!(m.runs >= 2, "{m:?}");
            assert!(spec_target(&m.op).is_some(), "{}", m.op);
            assert!(spec_ceiling_ms(&m.op).is_none(), "{} is not enforced", m.op);
        }
        assert!(out[0].median_ms > 0.0, "a build takes time");
        // the fan-out is timed on its own (a diff and 32 sends), not as a difference of builds
        // that clamps to 0: it is small, but never nothing
        assert!(
            out[3].median_ms > 0.0 && out[3].median_ms < out[0].median_ms,
            "{:?} against {:?}",
            out[3],
            out[0]
        );
        assert!(
            spec_target("site_build_live")
                .unwrap()
                .contains("compare with render")
        );
        for op in ["site_event_after_land", "site_event_after_view_write"] {
            assert!(
                spec_target(op).unwrap().contains("< 1 s p95 at 10k blocks"),
                "{op}"
            );
            // final review I2: the large tier says what it measures, without "at 10k blocks"
            let large = spec_target(&format!("{op}_50k")).unwrap();
            assert_eq!(
                large,
                "< 1 s p95, the 10k-block budget applied at 50k blocks (proposed, ledger F4; reported until the founder rules)",
                "{op}_50k"
            );
        }
        assert!(spec_target("site_get_page").unwrap().contains("< 5 ms p95"));
        assert!(
            spec_target("site_fanout_32")
                .unwrap()
                .contains("32 open pages")
        );
        assert!(
            spec_target("site_get_page_50k")
                .unwrap()
                .contains("large tier"),
            "the large tier states its budget"
        );
        assert!(!dir.path().join("p-site").exists(), "the copy is removed");
    }

    /// The site ops hold no socket and run for minutes at 50k: the daemon they run on must stay
    /// up past its idle timeout while the hold lives, and exit idle once it is dropped.
    #[test]
    fn lsperf2_the_site_ops_daemon_outlives_its_idle_timeout() {
        rdy_model::seed_ids_for_tests(0x6c73_7067);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        testkit::generate_tree(&proj, 1, 2, 4);
        drop(Rdy::open(&proj).expect("open"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("client runtime");
        let (run, hold) = site_daemon_start(&proj, Duration::from_millis(300));
        // The client is dropped inside the runtime and the runtime is driven a moment more: on
        // Windows a named-pipe handle closes when its cancelled I/O completes, and a runtime that
        // is not polled again never delivers that completion, so the daemon would keep the
        // connection (and the idle timer would never arm).
        let connect_and_close = || {
            rt.block_on(async {
                drop(daemon_ready(&proj).await);
                tokio::time::sleep(Duration::from_millis(100)).await;
            })
        };
        connect_and_close();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(run.handle().keepers() >= 1, "the hold keeps the daemon up");
        connect_and_close();
        drop(hold);
        let started = Instant::now();
        // the idle timer runs again: the daemon exits on its own
        run.wait().expect("the daemon exits idle");
        assert!(started.elapsed() < Duration::from_secs(10));
        rdy_model::unseed_ids_for_tests();
    }

    /// The review ops run end to end on a small tree, after the in-flight and tension ops.
    #[test]
    fn seperf1_the_review_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7365_6570);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        let mut scratch = vec![];
        tier_inflight(&mut scratch, &mut r, &fx, "", &runs, 40);
        tier_tensions(&mut scratch, &mut r, &fx, "", &runs, 40, 10);
        let mut out = vec![];
        tier_reviews(&mut out, &mut r, "", &runs, (3, 4));
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "review_requests_all_1k",
                "review_next_1k",
                "review_submit_lookup_1k",
                "review_submit_1k",
                "review_submit_nolease_1k",
                "review_accept_1k",
                "review_requests_sparse_area"
            ]
        );
    }

    #[test]
    fn ibperf1_the_inbox_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x6962_7066);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        let mut scratch = vec![];
        tier_inflight(&mut scratch, &mut r, &fx, "", &runs, 40);
        tier_tensions(&mut scratch, &mut r, &fx, "", &runs, 40, 10);
        let mut out = vec![];
        tier_inbox(&mut out, &mut r, &fx, "", &runs, 12);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            ["inbox_fetch_200_1k", "inbox_in_flight_1k", "inbox_ack_1k"]
        );
    }

    #[test]
    fn ibperf1_the_inbox_ops_state_their_targets() {
        for op in ["inbox_fetch_200_1k", "inbox_in_flight_1k", "inbox_ack_1k"] {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        assert!(
            spec_target("inbox_fetch_200_1k")
                .unwrap()
                .contains("< 5 ms p95")
        );
        assert!(
            spec_target("inbox_ack_1k_50k")
                .unwrap()
                .contains("no spec target")
        );
    }

    #[test]
    fn seperf1_the_review_ops_state_their_targets() {
        for op in [
            "review_requests_all_1k",
            "review_next_1k",
            "review_submit_lookup_1k",
            "review_submit_1k",
            "review_submit_nolease_1k",
            "review_accept_1k",
            "review_requests_sparse_area",
        ] {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        for op in ["review_submit_1k", "review_submit_nolease_1k"] {
            assert!(spec_target(op).unwrap().contains("< 10 ms p95"), "{op}");
        }
        assert!(
            spec_target("review_next_1k_50k")
                .unwrap()
                .contains("no spec target")
        );
    }

    #[test]
    fn d2perf1_the_m2d2_ops_state_their_targets() {
        for op in [
            "tension_carry_1k",
            "tension_log_close_50_1k",
            "tension_on_change_1k",
            "tension_on_change_delete_1k",
            "tension_on_change_view_op_1k",
            "tensions_full_1k",
            "tensions_canon",
            "gate_tensions_1k",
            "tension_value_1k",
            "tension_drift_1k",
            "tensions_canon_drift",
            "tensions_canon_drift_deep",
        ] {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        // final review M6: the value and drift ops time the tension delta and its report, not
        // the whole write, and their targets say so
        for op in ["tension_value_1k", "tension_drift_1k"] {
            let t = spec_target(op).unwrap();
            assert!(
                t.contains("the tension delta and on_change report of one write"),
                "{op}: {t}"
            );
        }
        // plan M2e2: the carry now times the whole write, which logs its moves
        for op in ["tension_carry_1k", "tension_log_close_50_1k"] {
            assert!(
                spec_target(op)
                    .unwrap()
                    .contains("recorded, no spec target"),
                "{op}"
            );
        }
        assert!(
            spec_target("tension_on_change_1k")
                .unwrap()
                .contains("< 10 ms p95")
        );
        assert!(
            spec_target("tensions_canon_50k")
                .unwrap()
                .contains("no spec target")
        );
    }

    /// After the view ops (which leave conflicted views open), the carry still carries: the tier
    /// closes what the earlier tiers left open.
    #[test]
    fn d1perf1_the_inflight_ops_carry_after_the_view_ops() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            tree: 1,
            materialize_cold: 2,
            incremental: 2,
            view_ops: 2,
            landing: 2,
            view_changes: 12,
            landing_views: 8,
        };
        prepare_rebased_view(&mut r, &fx, &runs);
        tier_views(&mut vec![], &mut r, &fx, "", &runs);
        assert!(
            !r.read()
                .conflicts(&Scope::Inflight)
                .expect("conflicts")
                .is_empty(),
            "the view ops leave a conflicted in-flight state"
        );
        let mut out = vec![];
        tier_inflight(&mut out, &mut r, &fx, "", &runs, 40);
        rdy_model::unseed_ids_for_tests();
        assert_eq!(out.len(), 7);
        assert!(
            r.read()
                .conflicts(&Scope::Inflight)
                .expect("conflicts")
                .is_empty()
        );
    }

    #[test]
    fn d1perf1_the_m2d1_ops_state_their_targets() {
        for op in [
            "context_inflight_1k",
            "impact_inflight_1k",
            "context_view_1k",
            "impact_view_1k",
            "context_inflight_1k_50k",
        ] {
            assert!(spec_target(op).unwrap().contains("< 5 ms p95"), "{op}");
        }
        for op in [
            "inflight_build_1k",
            "coord_build_1k",
            "mcp_params_9mib",
            "mcp_write_9mib",
        ] {
            assert!(spec_target(op).unwrap().contains("no spec target"), "{op}");
        }
        assert!(spec_target("inflight_carry").unwrap().contains("< 1 ms"));
        assert!(fsync_bound("mcp_write_9mib") && !fsync_bound("mcp_params_9mib"));
    }

    /// Final-review fix round 1: the coordination ops run end to end on small projects (n
    /// scaled down) and state their targets.
    #[test]
    fn d1perf1_the_coord_ops_run_and_state_their_targets() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let runs = Runs {
            write: 2,
            read: 2,
            tree: 1,
            materialize_cold: 1,
            incremental: 1,
            view_ops: 1,
            landing: 1,
            view_changes: 1,
            landing_views: 1,
        };
        let mut out = vec![];
        tier_coord(&mut out, dir.path(), "", &runs, 20);
        rdy_model::unseed_ids_for_tests();
        let names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            names,
            [
                "write_expired_intents_1k",
                "brief_expired_intents_1k",
                "write_settled_alts_1k",
                "open_chosen_alts_100",
                "propose_chosen_alts_100"
            ]
        );
        for op in names {
            let target = spec_target(op).unwrap_or_else(|| panic!("{op} has no target"));
            let budget = if op.starts_with("open_") {
                "< 2 s"
            } else {
                "< 5 ms p95"
            };
            assert!(target.contains(budget), "{op}: {target}");
        }
        assert!(fsync_bound("propose_chosen_alts_100") && !fsync_bound("open_chosen_alts_100"));
        assert!(
            fsync_bound("write_expired_intents_1k") && !fsync_bound("brief_expired_intents_1k")
        );
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored d1perf1"]
    fn d1perf1_the_m2d1_ops_have_spec_targets_and_run() {
        let ops = [
            "inflight_build_1k",
            "inflight_carry",
            "context_inflight_1k",
            "impact_inflight_1k",
            "context_view_1k",
            "impact_view_1k",
            "coord_build_1k",
            "mcp_params_9mib",
            "mcp_write_9mib",
            "write_expired_intents_1k",
            "brief_expired_intents_1k",
            "write_settled_alts_1k",
            "open_chosen_alts_100",
            "propose_chosen_alts_100",
        ];
        for op in ops {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        let ms = run_workload();
        for op in ops {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0);
        }
    }

    #[test]
    fn enperf1_the_entity_ops_run_on_a_small_tree() {
        rdy_model::seed_ids_for_tests(0x7064_6566);
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let docs = testkit::generate_tree(&proj, 2, 3, 12);
        let mut r = Rdy::open(&proj).expect("open");
        land(&mut r, "work").expect("land work");
        let fx = fixture(&r, &docs);
        let runs = Runs {
            write: 1,
            read: 2,
            ..TYPICAL_RUNS
        };
        let mut out = vec![];
        tier_entities(&mut out, &mut r, &fx, "", &runs);
        let ops: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        assert_eq!(
            ops,
            vec![
                "lexicon_build",
                "entity_search",
                "search_coverage_sort",
                "suggestions_after_write",
                "coverage_all",
                "coverage_carry",
                "coverage_report_cold",
                "coverage_carry_hub"
            ]
        );
        for op in ops {
            assert!(spec_target(op).is_some(), "{op} has no target text");
        }
        rdy_model::unseed_ids_for_tests();
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored enperf1"]
    fn enperf1_entity_ops_have_targets_and_run() {
        let ms = run_workload();
        for op in [
            "lexicon_build",
            "entity_search",
            "search_coverage_sort",
            "suggestions_after_write",
            "coverage_all",
            "coverage_carry",
            "coverage_report_cold",
            "coverage_carry_hub",
        ] {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0, "{op}");
        }
    }

    /// The bench machine class that the nightly deep perf run compares against.
    const BENCH_CLASS: &str = "Ubuntu 26.04.1 LTS / AMD Ryzen 7 9800X3D 8-Core Processor / ext4";

    /// The render and diff ops that the refresh moved from recorded to compared.
    const NEWLY_TARGETED_OPS: [&str; 11] = [
        "render_dense",
        "render_dense_50k",
        "site_build_live_dense",
        "render_profile",
        "render_stream_site",
        "render_stream_markdown",
        "render_stream_techdocs",
        "render_one_page",
        "site_versions_page",
        "site_versions_page_warm",
        "diff_since",
    ];

    /// The large-tier names that the same classes cover and the bench measures. No source list
    /// holds a large-tier name, so they are named here.
    const NEWLY_TARGETED_LARGE_OPS: [&str; 5] = [
        "site_build_live_dense_50k",
        "render_stream_site_50k",
        "render_stream_markdown_50k",
        "render_stream_techdocs_50k",
        "render_one_page_50k",
    ];

    fn checked_in_classes() -> BTreeMap<String, Baseline> {
        crate::report::parse_baselines(include_str!("../qa-baseline.json"))
            .expect("the baseline parses")
    }

    /// Every op that a compared run judges has a row in the bench class, and its median can be
    /// compared against: a zero median would make every later run a regression.
    #[test]
    fn r67015_every_targeted_op_has_a_baseline_row() {
        let classes = checked_in_classes();
        let bench = &classes[BENCH_CLASS];
        for op in NEWLY_TARGETED_OPS.iter().chain(&NEWLY_TARGETED_LARGE_OPS) {
            assert_eq!(target_class(op), Some(TargetClass::Target), "{op}");
        }
        let mut names: BTreeSet<&str> = mg3_registry().into_iter().collect();
        names.extend(NEWLY_TARGETED_OPS);
        names.extend(NEWLY_TARGETED_LARGE_OPS);
        names.extend(
            classes
                .values()
                .flat_map(|c| c.ops.keys().map(String::as_str)),
        );
        let targeted: Vec<&str> = names
            .into_iter()
            .filter(|op| target_class(op).is_some_and(|c| !c.informational()))
            .collect();
        assert!(targeted.len() > 100, "{} targeted ops", targeted.len());
        let missing: Vec<&&str> = targeted
            .iter()
            .filter(|op| !bench.ops.contains_key(**op))
            .collect();
        assert!(missing.is_empty(), "targeted ops with no row: {missing:?}");
        let zero: Vec<&&str> = targeted
            .iter()
            .filter(|op| bench.ops[**op].median_ms <= 0.0)
            .collect();
        assert!(zero.is_empty(), "targeted rows with no median: {zero:?}");
    }

    /// Every row of every class is a row of an op that the workloads still measure.
    #[test]
    fn r67015_no_row_names_an_unknown_op() {
        let mut unknown = vec![];
        for (class, base) in checked_in_classes() {
            assert_eq!(base.machine, class);
            for (op, row) in &base.ops {
                assert_eq!(&row.op, op, "{class}");
                if target_class(op).is_none() {
                    unknown.push(format!("{class}: {op}"));
                }
            }
        }
        assert!(unknown.is_empty(), "rows of unknown ops: {unknown:?}");
    }

    #[test]
    fn tier1_a_typical_rebaseline_keeps_the_large_tier_and_a_typical_run_ignores_it() {
        let base = Baseline {
            machine: "x".into(),
            ops: [
                ("context".to_string(), m("context", 1.0)),
                ("context_50k".to_string(), m("context_50k", 5.0)),
            ]
            .into(),
        };
        let merged = merge_baseline(Some(&base), "x", &[m("context", 2.0), m("render", 9.0)]);
        assert_eq!(
            merged.ops["context"].median_ms, 2.0,
            "measured ops are replaced"
        );
        assert_eq!(merged.ops["context_50k"].median_ms, 5.0, "the rest is kept");
        assert_eq!(merged.ops["render"].median_ms, 9.0, "new ops are added");
        let typical = typical_only(&merged);
        assert!(typical.ops.contains_key("context") && !typical.ops.contains_key("context_50k"));
        let fresh = merge_baseline(None, "y", &[m("context", 3.0)]);
        assert_eq!((fresh.machine.as_str(), fresh.ops.len()), ("y", 1));
    }

    /// The temp root's sweep between tiers keeps the named entries and removes every other one,
    /// directories and files alike; both workload bodies sweep with their own keep list.
    #[test]
    fn sweep_scratch_keeps_the_named_entries_and_removes_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for d in ["p", "site_cold0/a/b", "checks"] {
            std::fs::create_dir_all(root.join(d)).expect("mkdir");
        }
        std::fs::write(root.join("p/f"), "kept").expect("write");
        std::fs::write(root.join("site_cold0/a/b/f"), "gone").expect("write");
        std::fs::write(root.join("index.snapshot"), "kept").expect("write");
        std::fs::write(root.join("d-0.rdydump"), "gone").expect("write");
        sweep_scratch(root, &TYPICAL_KEEP);
        let mut left: Vec<String> = std::fs::read_dir(root)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["index.snapshot", "p"]);
        assert!(root.join("p/f").is_file());
        sweep_scratch(root, &[]);
        assert_eq!(std::fs::read_dir(root).expect("read_dir").count(), 0);
        let src = include_str!("perf.rs");
        let body = |f: &str| {
            let from = src.find(f).expect(f);
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(body("pub fn run_workload(").contains("sweep_scratch(dir.path(), &TYPICAL_KEEP);"));
        assert!(body("fn run_large_tier(").contains("sweep_scratch(parent, &LARGE_KEEP);"));
    }

    /// r6701: the two pull rows are measured on the dump they are given, and are recorded only:
    /// no ceiling and no baseline row, so a run never fails on them.
    #[test]
    fn r6701_pull_rows_are_recorded_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).expect("mkdir");
        let mut r = Rdy::init(&proj, "rdy-standard").expect("init");
        crate::sync_hub::land_doc(&mut r, "a");
        let dump = dir.path().join("p.rdydump");
        r.read().dump(&dump).expect("dump");
        r.close().expect("close");
        let mut out = vec![];
        tier_sync_pull_one(&mut out, &dump, 2).expect("both rows");
        let rows: Vec<(&str, usize)> = out.iter().map(|m| (m.op.as_str(), m.runs)).collect();
        assert_eq!(
            rows,
            [("sync_pull_one_landing", 2), ("sync_pull_no_change", 2)]
        );
        let baseline: serde_json::Value =
            serde_json::from_str(include_str!("../qa-baseline.json")).expect("the baseline parses");
        for v in compare(None, &out, Mode::Compare) {
            assert_eq!((v.status, v.pass), (Status::Recorded, true), "{v:?}");
            assert_eq!(target_class(&v.op), Some(TargetClass::NoTarget), "{v:?}");
            assert_eq!(spec_ceiling_ms(&v.op), None, "{v:?}");
            let text = v.spec_target.as_deref().expect("a stated text");
            assert!(text.starts_with("recorded, no spec target: "), "{text}");
            if v.op == "sync_pull_one_landing" {
                assert!(text.contains("the frozen full dump"), "{text}");
            }
            for class in baseline["classes"].as_object().expect("classes").values() {
                assert!(class["ops"].get(&v.op).is_none(), "{} is baselined", v.op);
            }
        }
    }

    #[test]
    #[ignore = "builds the 50k project; run with --ignored"]
    fn dperf1_the_large_tier_runs_the_daemon_ops_at_50k() {
        assert!(spec_target("daemon_write_single_50k").is_some());
        assert!(spec_target("daemon_cold_start_50k").is_some());
        let dir = tempfile::tempdir().expect("tempdir");
        let ms = run_large_tier(dir.path());
        rdy_model::unseed_ids_for_tests();
        for op in ["daemon_write_single_50k", "daemon_cold_start_50k"] {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            eprintln!("{op}: median {:.3} ms, p95 {:.3} ms", m.median_ms, m.p95_ms);
            assert!(m.median_ms > 0.0, "{op}: {m:?}");
        }
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored bperf1"]
    fn bperf1_the_edit_loop_ops_have_spec_targets_and_run() {
        for op in ["brief_doc", "write_briefed", "write_consequences"] {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        let ms = run_workload();
        for op in ["brief_doc", "write_briefed", "write_consequences"] {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0);
        }
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored ae2perf1"]
    fn ae2perf1_search_has_a_target_and_runs() {
        assert!(spec_target("search_literal").is_some());
        let ms = run_workload();
        let m = ms
            .iter()
            .find(|m| m.op == "search_literal")
            .expect("search_literal missing");
        assert!(m.median_ms > 0.0);
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored c3perf1"]
    fn c3perf1_the_m2c3_ops_have_spec_targets_and_run() {
        let ops = [
            "brief_inflight_50",
            "view_consequences_200",
            "landing_consequences",
        ];
        for op in ops {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        let ms = run_workload();
        for op in ops {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0);
        }
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored cperf1"]
    fn cperf1_the_code_index_ops_have_targets_and_run() {
        for op in ["code_index_build", "brief_code"] {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        let ms = run_workload();
        for op in ["code_index_build", "brief_code"] {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0);
        }
    }

    #[test]
    #[ignore = "runs the typical perf workload; cargo test -p rdy-qa --release --lib -- --ignored wcperf1"]
    fn wcperf1_the_working_copy_ops_have_targets_and_run() {
        for op in ["wc_project_typical", "wc_plan_one_doc"] {
            assert!(spec_target(op).is_some(), "{op} has no target");
        }
        let ms = run_workload();
        for op in ["wc_project_typical", "wc_plan_one_doc"] {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0);
        }
    }

    #[test]
    fn wcperf1_the_working_copy_tier_measures_both_ops_on_a_small_project() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("p");
        std::fs::create_dir_all(&proj).unwrap();
        testkit::generate_tree(&proj, 2, 2, 5);
        let mut r = Rdy::open(&proj).unwrap();
        land(&mut r, "work").unwrap();
        let mut out = vec![];
        tier_wc(&mut out, &r, dir.path());
        for op in ["wc_project_typical", "wc_plan_one_doc"] {
            let m = out
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0, "{op}: {m:?}");
        }
    }

    #[test]
    fn cperf1_a_synthetic_history_has_every_commit_and_its_citations() {
        let cite = vec!["c-AAAAA".to_string(), "c-BBBBB".to_string()];
        let g = crate::git_repo::GitRepo::synthetic(30, 7, &cite);
        assert_eq!(g.run(&["rev-list", "--count", "HEAD"]), "30");
        let repo = rdy_engine::code_index::CodeRepo {
            configured: g.configured(),
            root: std::fs::canonicalize(g.path()).unwrap(),
        };
        let idx = rdy_engine::code_index::build(&repo).unwrap();
        assert_eq!(idx.commits, 30);
        assert_eq!(idx.cited["c-AAAAA"].len(), 30, "every commit cites both");
        assert!(idx.files.contains_key("src/f0.rs"));
    }

    #[test]
    fn hf1perf_the_bound_ops_have_targets_and_run() {
        let dir = tempfile::tempdir().unwrap();
        let ms = bound_ops(dir.path());
        for op in [
            "refuse_import_20mb_scalar",
            "refuse_check_20mb_scalar",
            "refuse_import_symlink",
            "blob_forged_manifest_refuse",
            "figure_forged_manifest_refuse",
            "pack_resolve_1000_areas",
            "areas_lookup_100k_globs",
            "areas_lookup_pathological",
            "pack_resolve_2000_types",
        ] {
            assert!(spec_target(op).is_some(), "{op}");
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0, "{op}: {m:?}");
        }
    }

    #[test]
    fn hf1perf_the_stdio_mcp_ops_have_targets_and_run() {
        let dir = tempfile::tempdir().unwrap();
        let ms = stdio_mcp_ops(dir.path());
        for op in [
            "mcp_stdio_overview",
            "mcp_stdio_write_max_ops",
            "mcp_stdio_oversized_line",
        ] {
            assert!(spec_target(op).is_some(), "{op}");
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0, "{op}: {m:?}");
        }
    }

    #[test]
    #[ignore = "runs the full workload; run with --ignored"]
    fn dperf1_the_daemon_ops_have_spec_targets_and_run() {
        assert!(spec_target("daemon_write_single").is_some());
        assert!(spec_target("daemon_cold_start").is_some());
        assert!(spec_target("new_doc_single").is_some());
        let ms = run_workload();
        for op in ["new_doc_single", "daemon_write_single", "daemon_cold_start"] {
            let m = ms
                .iter()
                .find(|m| m.op == op)
                .unwrap_or_else(|| panic!("{op} missing"));
            assert!(m.median_ms > 0.0, "{op}: {m:?}");
        }
    }

    fn dgm12_args(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    /// Every file under `dir`, found by a walk that shares nothing with the counters it checks.
    fn dgm12_walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = vec![];
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                found.extend(dgm12_walk(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    /// Task 12: the 10k plan declares 10000 docs and 1000 diagrams, 250 in each of the four drawn
    /// families, each with its own label; a 20-doc sample built by the same code agrees with the
    /// plan block for block.
    #[test]
    fn dgm12_fixture_has_the_declared_diagram_distribution() {
        let big = DiagramCorpus::RENDERER_10K;
        assert_eq!((big.folders, big.docs_per_folder), (1000, 10));
        assert_eq!(big.docs(), 10_000);
        assert_eq!(big.diagrams(), 1000);
        assert_eq!(big.per_family(), [250, 250, 250, 250]);
        assert_eq!(TEXT_BLOCKS_PER_DOC, 3);
        assert_eq!(DIAGRAM_EVERY, 10);
        assert_eq!(SHARED_FIGURE_DOCS, 10);
        let sources: BTreeSet<String> = big
            .diagram_docs()
            .enumerate()
            .map(|(k, n)| diagram_source(k, n))
            .collect();
        assert_eq!(
            sources.len(),
            1000,
            "each label differs, so no asset repeats"
        );
        // every family's source draws; none is invalid or undrawn
        for k in 0..4 {
            let src = diagram_source(k, 7);
            assert!(
                matches!(
                    rdy_render::diagram::render(&src),
                    rdy_render::diagram::Diagram::Svg(_)
                ),
                "family {k} does not draw: {src}"
            );
        }

        let small = DiagramCorpus::SAMPLE;
        assert_eq!((small.folders, small.docs_per_folder), (2, 10));
        assert_eq!(small.docs(), 20);
        assert_eq!(small.diagrams(), 2);
        assert_eq!(small.per_family(), [1, 1, 0, 0]);

        let dir = tempfile::tempdir().expect("tempdir");
        let (r, docs) = build_diagram_corpus(&dir.path().join("p"), small);
        assert_eq!(docs.len(), 20);
        let m = r.read().materialized(&Scope::Canon).expect("canon");
        let of = |ty: &str| m.iter().filter(|b| b.block_type == ty).collect::<Vec<_>>();
        assert_eq!(of("doc").len(), 20);
        assert_eq!(of("section").len(), 20);
        assert_eq!(of("claim").len(), 20 * TEXT_BLOCKS_PER_DOC);
        assert_eq!(of("diagram").len(), 2);
        assert_eq!(of("figure").len(), SHARED_FIGURE_DOCS);
        let section_of = |n: usize| {
            let doc = m.resolve_path(&docs[n]).expect("doc path");
            m.children(Some(&doc))[0].id.clone()
        };
        for (k, n) in small.diagram_docs().enumerate() {
            let section = section_of(n);
            let found = of("diagram")
                .into_iter()
                .find(|b| b.parent.as_ref() == Some(&section))
                .unwrap_or_else(|| panic!("doc {n} has no diagram"));
            assert_eq!(found.body, diagram_source(k, n));
            assert_eq!(
                found.fields.get("lang"),
                Some(&rdy_model::FieldValue::Str("mermaid".into()))
            );
        }
        // one blob, referenced by ten docs
        let blobs: BTreeSet<String> = of("figure")
            .iter()
            .map(|b| format!("{:?}", b.fields["blob"]))
            .collect();
        assert_eq!(blobs.len(), 1);
        let parents: BTreeSet<_> = of("figure").iter().map(|b| b.parent.clone()).collect();
        assert_eq!(
            parents,
            (0..SHARED_FIGURE_DOCS)
                .map(|n| Some(section_of(n)))
                .collect::<BTreeSet<_>>()
        );
    }

    /// Task 12 (fix round 1): doc numbers follow the tree the renderer walks, depth first in
    /// sibling order, not `generate_tree`'s creation order (all top-level folders, then the
    /// nested ones). With 12 folders, two nest (`part-10` under `area-0`, `part-11` under
    /// `area-1`) and a folder's subfolders come before its docs, so the first doc is nested.
    #[test]
    fn dgm12_docs_are_numbered_in_tree_order() {
        let plan = DiagramCorpus {
            folders: 12,
            docs_per_folder: 1,
        };
        let expected: Vec<String> = [
            "area-0/part-10/doc-0",
            "area-0/doc-0",
            "area-1/part-11/doc-0",
            "area-1/doc-0",
            "area-2/doc-0",
            "area-3/doc-0",
            "area-4/doc-0",
            "area-5/doc-0",
            "area-6/doc-0",
            "area-7/doc-0",
            "area-8/doc-0",
            "area-9/doc-0",
        ]
        .iter()
        .map(|p| p.to_string())
        .collect();
        let dir = tempfile::tempdir().expect("tempdir");
        let (r, docs) = build_diagram_corpus(&dir.path().join("p"), plan);
        assert_eq!(docs, expected, "doc paths in tree order");
        // the diagrams go to the docs numbered 0 and 10 in that order
        let m = r.read().materialized(&Scope::Canon).expect("canon");
        let with_diagram: BTreeSet<String> = m
            .iter()
            .filter(|b| b.block_type == "diagram")
            .map(|b| {
                let section = b.parent.as_ref().expect("section");
                let doc = m.doc_of(section).expect("doc");
                m.path_of(&doc.id).expect("doc path")
            })
            .collect();
        assert_eq!(
            with_diagram,
            BTreeSet::from([docs[0].clone(), docs[10].clone()])
        );
        assert_eq!(docs[0], "area-0/part-10/doc-0");
        assert_eq!(docs[10], "area-8/doc-0");
    }

    /// Task 12: the counters read the files the render wrote. Exact numbers on a small tree of
    /// known bytes, then agreement with an independent walk of a rendered sample. No duration is
    /// asserted.
    #[test]
    fn dgm12_report_counts_actual_output_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("fake");
        let put = |rel: &str, bytes: &[u8]| {
            let path = out.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, bytes).expect("write");
        };
        let a = "<nav aria-label=\"Pages\"><ul>x</ul></nav><template data-copy-page hidden>a &amp; b</template>";
        let b = "<nav aria-label=\"Pages\">longer sidebar</nav><template data-copy-page hidden>\u{e9}</template><p>t</p>";
        put("a.html", a.as_bytes());
        put("sub/b.html", b.as_bytes());
        put("go/c.html", b"<p>no sidebar</p>");
        put("assets/diagrams/0.svg", b"<svg/>");
        put("assets/1.png", b"abcd");
        let f = RenderFacts::of(&out, 10_000, 1000).expect("facts");
        let sidebar_a = "<nav aria-label=\"Pages\"><ul>x</ul></nav>".len();
        let sidebar_b = "<nav aria-label=\"Pages\">longer sidebar</nav>".len();
        assert_eq!(f.files, 5);
        assert_eq!(f.bytes, a.len() + b.len() + 17 + 6 + 4);
        assert_eq!(f.html_bytes, a.len() + b.len() + 17);
        assert_eq!(f.svg_bytes, 6);
        // the bytes inside the template as serialized: entity escapes count, the tags do not,
        // and a two-byte letter counts as two
        assert_eq!(f.copy_bytes, "a &amp; b".len() + 2);
        assert_eq!(f.copy_max_page_bytes, "a &amp; b".len());
        assert_eq!(f.sidebar_bytes, sidebar_a + sidebar_b);
        assert_eq!(f.sidebar_max_page_bytes, sidebar_b);
        assert_eq!(
            f.line(),
            format!(
                "render_diagrams_10k: docs=10000 diagrams=1000 files=5 bytes={} html_bytes={} \
                 copy_bytes=11 svg_bytes=6 sidebar_bytes={} copy_max_page_bytes=9 \
                 sidebar_max_page_bytes={sidebar_b}",
                f.bytes, f.html_bytes, f.sidebar_bytes
            )
        );

        // a rendered sample
        let proj = dir.path().join("p");
        let (r, docs) = build_diagram_corpus(&proj, DiagramCorpus::SAMPLE);
        let site = dir.path().join("site");
        std::fs::create_dir_all(&site).expect("mkdir");
        rdy_render::render_site(&r.read(), &Scope::Canon, &site).expect("render");
        let f = RenderFacts::of(&site, 20, 2).expect("facts");
        let files = dgm12_walk(&site);
        let size = |p: &std::path::PathBuf| std::fs::metadata(p).expect("metadata").len() as usize;
        assert_eq!(f.files, files.len());
        assert_eq!(f.bytes, files.iter().map(size).sum::<usize>());
        assert_eq!(
            f.html_bytes,
            files
                .iter()
                .filter(|p| p.extension().is_some_and(|e| e == "html"))
                .map(size)
                .sum::<usize>()
        );
        assert_eq!(
            f.svg_bytes,
            files
                .iter()
                .filter(|p| p.starts_with(site.join("assets/diagrams")))
                .map(size)
                .sum::<usize>()
        );
        assert!(f.sidebar_bytes > 0 && f.sidebar_max_page_bytes <= f.sidebar_bytes);
        assert!(f.copy_max_page_bytes <= f.copy_bytes);
        // the first authored doc in tree order has a page of its own
        let first = RenderFacts::page(&site.join(format!("{}.html", docs[0]))).expect("first doc");
        assert!(first.1 > 0, "the first doc's page carries a sidebar");
    }

    /// Task 12: the 10k measurement is its own mode. No argument keeps the gate workload; the
    /// exact flag selects the measurement; anything else is the usage text. The binary's gate
    /// branch calls `run_workload`, and `run_workload` never calls the measurement.
    #[test]
    fn dgm12_renderer_mode_is_separate_from_the_gate_workload() {
        let usage = "usage: qa-perf [--renderer-10k]".to_string();
        assert_eq!(perf_mode(&[]), Ok(PerfMode::Gate));
        assert_eq!(
            perf_mode(&dgm12_args(&["--renderer-10k"])),
            Ok(PerfMode::Renderer10k)
        );
        for bad in [
            vec!["--renderer-10k", "--renderer-10k"],
            vec!["--renderer-10k", "x"],
            vec!["x", "--renderer-10k"],
            vec!["--renderer"],
            vec!["--gate"],
            vec!["--Renderer-10k"],
            vec![""],
        ] {
            assert_eq!(perf_mode(&dgm12_args(&bad)), Err(usage.clone()), "{bad:?}");
        }
        let bin = include_str!("bin/qa-perf.rs");
        let gate = bin.find("PerfMode::Gate").expect("the gate branch");
        let renderer = bin
            .find("PerfMode::Renderer10k")
            .expect("the renderer branch");
        assert!(gate < renderer, "the gate branch comes first");
        assert!(bin[gate..renderer].contains("run_workload("));
        assert!(!bin[gate..renderer].contains("renderer_10k"));
        assert!(bin[renderer..].contains("renderer_10k()"));
        assert!(bin.contains("perf_mode(&args)"));
        assert!(bin.contains("eprintln!(\"{usage}\")"));
        assert!(bin.contains("std::process::exit(2)"));
        let src = include_str!("perf.rs");
        let from = src.find("pub fn run_workload(").expect("run_workload");
        let body = &src[from..from + src[from..].find("\n}\n").expect("its end")];
        assert!(!body.contains("renderer_10k"));
        assert!(!body.contains("PerfMode"));
    }

    #[test]
    fn qly8_query_perf_rows_have_fixed_budgets_and_exact_classes() {
        assert_eq!(
            QUERY_OPS,
            [
                "query_step_cap",
                "query_row_cap",
                "query_top_implementers_100k",
                "query_planned_decision_keys_100k",
                "query_reference_paths_100k"
            ]
        );
        for (op, budget) in [(QUERY_OPS[0], "10,000 ms"), (QUERY_OPS[1], "5,000 ms")] {
            assert_eq!(target_class(op), Some(TargetClass::Proposed));
            assert!(spec_target(op).unwrap().contains(budget));
            assert_eq!(spec_ceiling_ms(op), None);
        }
        for op in &QUERY_OPS[2..] {
            assert_eq!(target_class(op), Some(TargetClass::NoTarget));
            assert!(spec_target(op).unwrap().contains("no spec target"));
        }
        assert!(include_str!("perf.rs").contains("query_workload(&mut out"));
        assert_eq!(target_class("query_step_cap_50k"), None);
    }

    #[test]
    fn qly8_query_perf_recipe_arithmetic_reaches_exact_caps_without_timing_assertions() {
        let m: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/query/m5c-input-v1.json")).unwrap();
        let bench = &m["perf_step_case"];
        assert_eq!(bench["blocks"], 250_000);
        assert_eq!(bench["extra_prose"], 248_997);
        assert_eq!(bench["sort_stages"], 11);
        assert_eq!(bench["limit"], 249_000);
        assert_eq!(
            bench["blocks"].as_u64().unwrap()
                + 1000
                + 500_000
                + bench["sort_stages"].as_u64().unwrap() * 250_000
                + 250_000
                + bench["limit"].as_u64().unwrap(),
            4_000_000
        );
        let steps = &m["cap_cases"]["steps"];
        let starts = m["fanout_cost_recipe"]["starts"].as_u64().unwrap();
        let targets = steps["hub_targets"].as_u64().unwrap();
        let limit = steps["limit"].as_u64().unwrap();
        let sorts = steps["sort_stages"].as_u64().unwrap();
        let rows = starts * targets;
        assert_eq!(rows, m["cap_cases"]["rows"]["row_cap"]);
        assert_eq!(
            1003 + 1000 + starts * targets * 2 + sorts * rows + rows + limit,
            steps["steps"].as_u64().unwrap()
        );
        assert_eq!(steps["past_limit"].as_u64().unwrap(), limit + 1);
        assert_eq!(
            m["cap_cases"]["rows"]["hub_targets"].as_u64().unwrap() * starts,
            rows + starts
        );
        assert_eq!(steps["refusal_stage"], 17);
        assert_eq!(m["cap_cases"]["rows"]["refusal_stage"], 3);
    }

    #[test]
    fn qly8_question_examples_have_live_decisions_planned_notes_and_reference_paths() {
        let dir = tempfile::tempdir().unwrap();
        let r = query_examples_fixture(dir.path(), 0);
        let scope = Scope::View("work".into());
        for text in QUERY_EXAMPLES {
            let result = r.read().query_rows(&scope, text).unwrap();
            assert!(!result.rows.is_empty(), "empty question: {text}");
        }
    }

    // M3 gate Task 3 (FW-PF3 D-PACK3): the paused perf rule and the untargeted rows.

    fn mg3_base(ops: &[(&str, f64)]) -> Baseline {
        Baseline {
            machine: "x".into(),
            ops: ops
                .iter()
                .map(|(op, median)| (op.to_string(), m(op, *median)))
                .collect(),
        }
    }

    /// A targeted row fails when its median is at least twice its baseline, with no margin by
    /// op class and no absolute floor: a write, a read and a sub-floor read follow one rule.
    #[test]
    fn mg3_twice_the_baseline_is_the_regression_boundary() {
        let base = mg3_base(&[
            ("brief_doc", 1.0),
            ("write_single", 10.0),
            ("render", 100.0),
            ("context", 0.01),
        ]);
        let under = compare(
            Some(&base),
            &[
                m("brief_doc", 1.99),
                m("write_single", 19.9),
                m("render", 199.0),
                m("context", 0.0199),
            ],
            Mode::Compare,
        );
        for v in &under {
            assert_eq!(target_class(&v.op).map(|c| c.informational()), Some(false));
            assert_eq!((v.status, v.pass), (Status::Pass, true), "{v:?}");
        }
        let at = compare(
            Some(&base),
            &[
                m("brief_doc", 2.0),
                m("write_single", 20.0),
                m("render", 200.0),
                m("context", 0.02),
            ],
            Mode::Compare,
        );
        for v in &at {
            assert_eq!((v.status, v.pass), (Status::Regressed, false), "{v:?}");
            let d = v.delta_pct.expect("a delta");
            assert!((d - 100.0).abs() < 1e-6, "{v:?}");
        }
        assert_eq!(Status::Regressed.label(), "REGRESSED");
    }

    /// A row with no spec target is recorded on the bench whatever its baseline: absent, or
    /// present at any ratio. Its ratio is shown when a baseline exists. A targeted row with no
    /// baseline still fails.
    #[test]
    fn mg3_no_target_rows_are_reported_even_without_a_baseline() {
        let informational = [
            "log_full",
            "include_200",
            "check_queue",
            "export_import",
            "site_get_page",
            "site_event_after_land_50k",
            "m3_readiness",
            "m3_answer_relay",
            "m3_policy_land",
            "m3_compact",
            "publication_check",
        ];
        let base = mg3_base(&[("history_100", 1.0)]);
        for op in informational {
            let class = target_class(op).unwrap_or_else(|| panic!("{op} has no class"));
            assert!(class.informational(), "{op}: {class:?}");
            for b in [None, Some(&base)] {
                let v = compare(b, &[m(op, 1e6)], Mode::Compare);
                assert_eq!(
                    (v[0].status, v[0].pass, v[0].baseline_ms),
                    (Status::Recorded, true, None),
                    "{op}"
                );
            }
            let with = mg3_base(&[(op, 1.0)]);
            let v = compare(Some(&with), &[m(op, 10.0)], Mode::Compare);
            assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true), "{op}");
            assert_eq!(v[0].baseline_ms, Some(1.0), "{op}");
            assert!((v[0].delta_pct.expect("a delta") - 900.0).abs() < 1e-6);
        }
        // the corrected borrow: include_200 states no target of its own
        let t = spec_target("include_200").expect("include_200 text");
        assert!(t.starts_with("no spec target: "), "{t}");
        assert!(t.contains("< 50 ms") && t.contains("context"), "{t}");
        // a targeted row with no baseline fails, in a class baseline and with none
        for b in [None, Some(&base)] {
            let v = compare(b, &[m("last_changes_doc", 1.0)], Mode::Compare);
            assert_eq!((v[0].status, v[0].pass), (Status::Unbaselined, false));
        }
        // the report shows the recorded row's ratio and the rule
        let with = mg3_base(&[("log_full", 1.0)]);
        let perf = compare(Some(&with), &[m("log_full", 10.0)], Mode::Compare);
        let report = crate::report::Report {
            revision: "r".into(),
            dirty: false,
            machine: "m".into(),
            mode: "full".into(),
            duration_secs: 0.0,
            pass: true,
            gates: vec![],
            areas: vec![],
            perf,
            perf_note: String::new(),
            failing_seeds: vec![],
            notes: vec![],
            guarded: BTreeMap::new(),
            os_excluded: Vec::new(),
            timing: Default::default(),
            failed_binaries: vec![],
        };
        let md = crate::report::markdown(&report);
        assert!(
            md.contains("| log_full | 10.000 | 10.000 | 1 | 1.000 | +900% (10.00x) | RECORDED |"),
            "{md}"
        );
        assert!(md.contains(crate::report::PERF_RULE_NOTE), "{md}");
        assert!(
            md.contains("0 targeted, 1 with no spec target or a proposed target, 0 unclassified."),
            "{md}"
        );
    }

    /// The closed ceiling set is enforced on p95 in every mode, independent of the median and of
    /// the baseline. A `_50k` row and an informational row have no ceiling.
    #[test]
    fn mg3_explicit_ceilings_still_fail_on_p95() {
        let set = [
            ("tree_full", 5.0),
            ("tree_full_memo", 5.0),
            ("brief_doc", 5.0),
            ("version_position", 5.0),
            ("view_materialize_cold", 50.0),
            ("view_cold", 50.0),
            ("view_materialize_incremental", 1.0),
            ("view_incremental", 1.0),
            ("render", 2000.0),
            ("cold_open", 2000.0),
            ("cold_open_lagging", 2000.0),
            ("daemon_cold_start", 2000.0),
            ("open_chosen_alts_100", 2000.0),
        ];
        let ceilings: Vec<&str> = mg3_registry()
            .into_iter()
            .filter(|op| target_class(op) == Some(TargetClass::Ceiling))
            .collect();
        let mut want: Vec<&str> = set.iter().map(|(op, _)| *op).collect();
        want.sort();
        let mut got = ceilings.clone();
        got.sort();
        got.dedup();
        assert_eq!(got, want, "the closed ceiling set");
        for (op, c) in set {
            assert_eq!(spec_ceiling_ms(op), Some(c), "{op}");
            let over = Measure {
                op: op.into(),
                median_ms: c / 10.0,
                p95_ms: c * 1.01,
                runs: 20,
            };
            let base = mg3_base(&[(op, c / 10.0)]);
            for v in [
                compare(Some(&base), std::slice::from_ref(&over), Mode::Compare),
                compare(None, std::slice::from_ref(&over), Mode::Compare),
                compare(None, std::slice::from_ref(&over), Mode::Record),
                not_compared(std::slice::from_ref(&over)),
            ] {
                assert_eq!(
                    (v[0].status, v[0].pass),
                    (Status::OverCeiling, false),
                    "{op}"
                );
            }
            let inside = Measure {
                p95_ms: c * 0.99,
                ..over.clone()
            };
            let v = compare(Some(&base), &[inside], Mode::Compare);
            assert_eq!((v[0].status, v[0].pass), (Status::Pass, true), "{op}");
            let large = format!("{op}{LARGE_SUFFIX}");
            assert_eq!(spec_ceiling_ms(&large), None, "{large}");
            assert_eq!(target_class(&large), Some(TargetClass::Target), "{large}");
        }
        // an informational row is never over a ceiling
        let huge = Measure {
            op: "render_cold".into(),
            median_ms: 1e7,
            p95_ms: 1e7,
            runs: 5,
        };
        let v = compare(None, &[huge], Mode::Compare);
        assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true));
    }

    /// A machine class the baseline does not hold compares nothing and writes nothing, and no
    /// row of it passes: an informational row is not recorded as a pass there.
    #[test]
    fn mg3_unknown_machine_never_becomes_a_passing_perf_run() {
        let measured = [
            m("log_full", 1.0),
            m("check_queue", 1.0),
            m("m3_compact", 1.0),
            m("publication_check", 1.0),
            m("history_100", 1.0),
        ];
        assert!(target_class("m3_compact").expect("a class").informational());
        let v = not_compared(&measured);
        assert_eq!(v.len(), measured.len());
        for v in &v {
            assert_eq!((v.status, v.pass), (Status::NotCompared, false), "{v:?}");
        }
        let over = Measure {
            op: "tree_full".into(),
            median_ms: 1.0,
            p95_ms: 6.0,
            runs: 20,
        };
        let v = not_compared(&[over]);
        assert_eq!((v[0].status, v[0].pass), (Status::OverCeiling, false));
        let d = tier_decision(true, false);
        assert_eq!(d, TierDecision::NotCompared);
        assert!(!d.writes_baseline(), "an unknown machine writes nothing");
        assert!(
            !not_compared(&measured).iter().any(|v| v.pass),
            "the tier fails"
        );
    }

    /// Every op name the workloads measure: the literal names passed to the measuring helpers,
    /// the names the tiers build from their op lists, and the `_50k` names of the baseline.
    fn mg3_registry() -> Vec<&'static str> {
        let src = include_str!("perf.rs");
        let body = &src[..src.find("#[cfg(test)]\nmod tests").expect("the tests")];
        let mut ops: Vec<&'static str> = vec![];
        for call in [
            "measure(",
            "measure_timed(",
            "coverage_hub(",
            "review_area(",
            "drift_canon(",
            "drift_canon_deep(",
        ] {
            let mut at = 0;
            while let Some(i) = body[at..].find(call) {
                let mut rest = body[at + i + call.len()..].trim_start();
                rest = rest.strip_prefix("&format!(").unwrap_or(rest);
                if let Some(lit) = rest.strip_prefix('"') {
                    let end = lit.find(['"', '{']).expect("a closed literal");
                    if end > 0 {
                        ops.push(&lit[..end]);
                    }
                }
                at += i + call.len();
            }
        }
        ops.extend(M3A_OPS);
        ops.extend(CK10_OPS);
        ops.extend(PUBLICATION_COST_OPS);
        ops.extend(PLAN_OPS);
        ops.extend(SITE_PROFILE_OPS);
        ops.extend(M3_OPS);
        ops.extend(QUERY_OPS);
        ops.extend(SD1_OPS);
        ops.extend([
            "load_chain",
            "load_chain_stop",
            "redaction_report",
            "redaction_land",
            "redaction_open",
            "redaction_dump",
            "export_md",
            "export_html",
            "export_pdf",
            "export_profile_md",
            "export_profile_html",
            "export_profile_pdf",
            "signature_check",
            "signature_check_sk",
        ]);
        ops.sort();
        ops.dedup();
        ops
    }

    /// The classification is closed: every row both workloads emit has a class by its exact
    /// name, no class comes from a prefix, and the five M3 rows are informational.
    #[test]
    fn mg3_every_m3_operation_has_a_target_class() {
        let ops = mg3_registry();
        assert!(ops.len() > 150, "{} ops", ops.len());
        let baseline: serde_json::Value =
            serde_json::from_str(include_str!("../qa-baseline.json")).expect("the baseline parses");
        let mut names: Vec<String> = ops.iter().map(|o| o.to_string()).collect();
        for class in baseline["classes"].as_object().expect("classes").values() {
            for op in class["ops"].as_object().expect("ops").keys() {
                names.push(op.clone());
            }
        }
        let mut missing = vec![];
        for op in &names {
            let Some(class) = target_class(op) else {
                missing.push(op.clone());
                continue;
            };
            // the class and the stated text agree
            let text = spec_target(op);
            match class {
                TargetClass::Ceiling => assert!(spec_ceiling_ms(op).is_some(), "{op}"),
                TargetClass::Target => {
                    let t = text.unwrap_or_else(|| panic!("{op} states no target"));
                    assert!(
                        !t.contains("no spec target") && !t.contains("no spec budget"),
                        "{op}: {t}"
                    );
                    assert_eq!(spec_ceiling_ms(op), None, "{op}");
                }
                TargetClass::FixedCeiling => {
                    let t = text.unwrap_or_else(|| panic!("{op} states no ceiling"));
                    assert!(t.starts_with("fixed ceiling < "), "{op}: {t}");
                    assert!(spec_ceiling_ms(op).is_some(), "{op}");
                }
                TargetClass::Proposed => {
                    assert!(
                        text.expect("a proposed target").contains("proposed"),
                        "{op}"
                    )
                }
                TargetClass::NoTarget => {
                    if let Some(t) = text {
                        assert!(
                            t.contains("no spec target")
                                || t.contains("no spec budget")
                                || t.starts_with("recorded"),
                            "{op}: {t}"
                        );
                    }
                    assert_eq!(spec_ceiling_ms(op), None, "{op}");
                }
            }
        }
        assert!(missing.is_empty(), "unclassified rows: {missing:?}");
        // no class by prefix: a name the registry does not hold has none
        for op in [
            "mg3_not_an_op",
            "write_new_thing",
            "propose_new_thing",
            "m3a_replay_2",
            "nonsense_50k",
            "m3_readiness_extra",
        ] {
            assert_eq!(target_class(op), None, "{op}");
        }
        assert_eq!(
            M3_OPS,
            [
                "m3_readiness",
                "m3_answer_relay",
                "m3_policy_land",
                "m3_compact",
                "publication_check"
            ]
        );
        for op in M3_OPS {
            assert_eq!(target_class(op), Some(TargetClass::NoTarget), "{op}");
            let t = spec_target(op).unwrap_or_else(|| panic!("{op} has no text"));
            assert!(t.starts_with("no spec target: "), "{op}: {t}");
            assert!(t.ends_with("(reported; no ceiling)"), "{op}: {t}");
        }
        // the typical workload measures them; the large tier does not
        let src = include_str!("perf.rs");
        let body = |f: &str| {
            let from = src.find(f).expect(f);
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(body("pub fn run_workload(").contains("tier_m3(&mut out, dir.path(), M3_RUNS)"));
        assert!(!body("fn run_large_tier(").contains("tier_m3("));
    }

    /// The five M3 rows on their fixed small fixtures, two runs each: each run produced a stored
    /// assessment and card, a relayed approval that landed, a landing the policy accepted, a
    /// compaction of a removed blob and a publication check. Counts only, never a time.
    #[test]
    fn mg3_small_m3_fixtures_do_the_named_work() {
        rdy_model::seed_ids_for_tests(0x6d67_3301);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = vec![];
        let facts = tier_m3(&mut out, dir.path(), 2);
        rdy_model::unseed_ids_for_tests();
        assert_eq!(
            out.iter().map(|m| m.op.as_str()).collect::<Vec<_>>(),
            M3_OPS,
            "the five rows, in order"
        );
        assert!(out.iter().all(|m| m.runs == 2), "{out:?}");
        assert_eq!(
            facts,
            M3Facts {
                claims: M3_CLAIMS,
                assessments: 2,
                cards: 2,
                relayed_landings: 2,
                policy_landings: 2,
                compactions: 2,
                checks: 2,
                selected_docs: M3_SELECTED_DOCS,
                visible_refs: M3_SELECTED_DOCS,
                links_outside: M3_SELECTED_DOCS,
                ..facts
            }
        );
        assert_eq!(
            (M3_CLAIMS, M3_SELECTED_DOCS, M3_BLOB_BYTES),
            (40, 20, 64 * 1024)
        );
        assert!(
            facts.removed_bytes >= M3_BLOB_BYTES as u64,
            "the removed blob: {facts:?}"
        );
        assert!(facts.logical_bytes > facts.removed_bytes, "{facts:?}");
        assert!(facts.allocated_bytes > 0, "{facts:?}");
    }

    /// sdl7 (SD1 Task 7; D-ANNKF): the four snapshot-delta rows are registered with their fixed
    /// workloads and fixed p95 ceilings. The closed ceiling set of the
    /// predecessor rows (`mg3_explicit_ceilings_still_fail_on_p95`) is unchanged: these rows are a
    /// class of their own, enforced on p95 and never compared with a baseline. The fixed
    /// workloads are arithmetic here; this test builds no store.
    #[test]
    fn sdl7_perf_recipes_and_fixed_ceilings_are_registered() {
        use crate::snapshot_delta_fixture as fx;
        let fixed = [
            ("snapshot_delta_read_cold", 250.0),
            ("snapshot_delta_read_warm", 5.0),
            ("snapshot_delta_land", 100.0),
            ("snapshot_delta_upgrade_large", 300_000.0),
        ];
        assert_eq!(SD1_OPS, fixed.map(|(op, _)| op));
        // the check-module rows share the class and its comparison
        let wasm = [
            ("wasm_pack_load_8m", 2000.0),
            ("wasm_check_10k", 10_000.0),
            ("wasm_check_depth3_1k", 10_000.0),
            ("wasm_pending_counts_10k", 2000.0),
            ("wasm_pack_structural_12m", 1000.0),
        ];
        assert_eq!(WASM_OPS, wasm.map(|(op, _)| op));
        for (op, c) in fixed.into_iter().chain(wasm) {
            assert_eq!(spec_ceiling_ms(op), Some(c), "{op}");
            assert_eq!(target_class(op), Some(TargetClass::FixedCeiling), "{op}");
            assert!(!TargetClass::FixedCeiling.informational());
            let t = spec_target(op).unwrap_or_else(|| panic!("{op} has no text"));
            assert!(t.starts_with("fixed ceiling < "), "{op}: {t}");
            // a row over its ceiling fails on p95 in every mode, with or without a baseline
            let over = Measure {
                op: op.into(),
                median_ms: c / 10.0,
                p95_ms: c * 1.01,
                runs: 5,
            };
            for v in [
                compare(None, std::slice::from_ref(&over), Mode::Compare),
                compare(None, std::slice::from_ref(&over), Mode::Record),
                not_compared(std::slice::from_ref(&over)),
            ] {
                assert_eq!(
                    (v[0].status, v[0].pass),
                    (Status::OverCeiling, false),
                    "{op}"
                );
            }
            // within it: a pass with no baseline row (never Unbaselined), and no regression
            // against a row that a later rebaseline would add
            let within = Measure {
                op: op.into(),
                median_ms: c / 2.0,
                p95_ms: c * 0.99,
                runs: 5,
            };
            let v = compare(None, std::slice::from_ref(&within), Mode::Compare);
            assert_eq!((v[0].status, v[0].pass), (Status::Pass, true), "{op}");
            let base = mg3_base(&[(op, c / 100.0)]);
            let v = compare(Some(&base), std::slice::from_ref(&within), Mode::Compare);
            assert_eq!(
                (v[0].status, v[0].pass),
                (Status::Pass, true),
                "{op}: no ratio rule"
            );
            let v = compare(None, std::slice::from_ref(&within), Mode::Record);
            assert_eq!(v[0].status, Status::Recorded, "{op}");
        }
        // the closed predecessor ceiling set holds exactly what it held
        for op in SD1_OPS.into_iter().chain(WASM_OPS) {
            assert_ne!(target_class(op), Some(TargetClass::Ceiling), "{op}");
            assert_eq!(
                target_class(&format!("{op}{LARGE_SUFFIX}")),
                Some(TargetClass::FixedCeiling)
            );
            assert_eq!(spec_ceiling_ms(&format!("{op}{LARGE_SUFFIX}")), None);
        }

        // the fixed workloads, as arithmetic only (nothing here builds them)
        assert_eq!(
            (
                fx::PERF_READ.blocks,
                fx::PERF_READ.landings,
                fx::PERF_READ.sets
            ),
            (10_000, 1_000, 10)
        );
        // 1,000 deltas: the root's whole map and ten set entries in each of the 999 others
        assert_eq!(fx::delta_entries(&fx::PERF_READ), 10_000 + 999 * 10);
        assert_eq!(
            (
                fx::PERF_UPGRADE.blocks,
                fx::PERF_UPGRADE.landings,
                fx::PERF_UPGRADE.sets
            ),
            (10_000, 10_000, 1)
        );
        assert_eq!(fx::logical_entries(&fx::PERF_UPGRADE), 100_000_000);
        assert_eq!(
            (
                fx::PERF_LAND_BLOCKS,
                fx::PERF_LAND_SETS,
                fx::PERF_LAND_DROPS
            ),
            (10_000, 10, 2)
        );
        // the objects each recipe makes, without building one
        assert_eq!(
            fx::object_count(&fx::PERF_READ),
            10_000 + 999 * 10 + 1_000 * 4
        );
        // the registration: the typical workload measures the first three rows and the large
        // tier the upgrade; the large store is never built by the ordinary tests
        let src = include_str!("perf.rs");
        let body = |f: &str| {
            let from = src.find(f).expect(f);
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(
            body("pub fn run_workload(").contains("tier_snapshot_delta(&mut out, dir.path());")
        );
        let large: String = body("fn run_large_tier(")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            large.contains(
                "sd1_upgrade_large(&mutout,parent,LARGE_RUNS.landing,crate::snapshot_delta_fixture::PERF_UPGRADE,);"
            ),
            "the large tier measures the upgrade row on the fixed recipe"
        );
        assert!(body("fn tier_snapshot_delta(").contains("sd1_reads("));
        assert!(body("fn tier_snapshot_delta(").contains("sd1_land("));
        assert!(!body("fn tier_snapshot_delta(").contains("sd1_upgrade_large("));
        // each row is a measured name in the workload source
        for op in SD1_OPS {
            assert!(
                src.matches(&format!("measure_timed(\"{op}\"")).count() == 1,
                "{op} is measured exactly once"
            );
        }
    }

    /// Bench-only: the three typical SD1 workloads on their fixed recipes, once. Run on the bench
    /// machine class, in release: `cargo test -p rdy-qa --release --lib sdl7_perf_workloads -- --ignored`.
    #[test]
    #[ignore = "bench only: builds the fixed SD1 read and land fixtures (10,000 blocks)"]
    fn sdl7_perf_workloads_run_on_their_fixed_recipes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = vec![];
        tier_snapshot_delta(&mut out, dir.path());
        assert_eq!(
            out.iter().map(|m| m.op.as_str()).collect::<Vec<_>>(),
            SD1_OPS[..3]
        );
        for m in &out {
            eprintln!(
                "{}: median {:.3} ms, p95 {:.3} ms",
                m.op, m.median_ms, m.p95_ms
            );
        }
    }

    /// The read and upgrade workloads' logic on small recipes, two runs each: each run's maps and
    /// hashes are checked as the fixed workloads check them. Counts only, never a time; the fixed
    /// recipes are the bench's.
    #[test]
    fn sdl7_small_perf_recipes_do_the_named_work() {
        use crate::snapshot_delta_fixture::Recipe;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut out = vec![];
        sd1_reads(
            &mut out,
            dir.path(),
            2,
            Recipe {
                blocks: 40,
                landings: 13,
                sets: 3,
            },
        );
        sd1_upgrade_large(
            &mut out,
            dir.path(),
            2,
            Recipe {
                blocks: 30,
                landings: 9,
                sets: 1,
            },
        );
        assert_eq!(
            out.iter().map(|m| m.op.as_str()).collect::<Vec<_>>(),
            [SD1_OPS[0], SD1_OPS[1], SD1_OPS[3]]
        );
        assert!(out.iter().all(|m| m.runs == 2), "{out:?}");
    }

    /// The five check-module rows: each exact name has its fixed p95 ceiling and the fixed
    /// class, states it, and is measured once in the workload source. Over its
    /// ceiling a row fails in every mode, a machine class with no baseline included; within it,
    /// compare passes it with no op baseline and never regresses it against one, and record
    /// records it.
    #[test]
    fn wck9_wasm_perf_rows_have_fixed_ceilings() {
        let ceilings = [
            ("wasm_pack_load_8m", 2000.0, "2,000"),
            ("wasm_check_10k", 10_000.0, "10,000"),
            ("wasm_check_depth3_1k", 10_000.0, "10,000"),
            ("wasm_pending_counts_10k", 2000.0, "2,000"),
            ("wasm_pack_structural_12m", 1000.0, "1,000"),
        ];
        assert_eq!(WASM_OPS, ceilings.map(|(op, _, _)| op));
        let src = include_str!("perf.rs");
        let body = |f: &str| {
            let from = src.find(f).expect(f);
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(
            body("pub fn run_workload(")
                .contains("tier_wasm_checks(&mut out, dir.path(), &WASM_BENCH);"),
            "the typical workload measures the rows on the bench recipe"
        );
        for (op, c, text) in ceilings {
            assert_eq!(spec_ceiling_ms(op), Some(c), "{op}");
            assert_eq!(target_class(op), Some(TargetClass::FixedCeiling), "{op}");
            let t = spec_target(op).unwrap_or_else(|| panic!("{op} has no text"));
            assert!(
                t.starts_with(&format!("fixed ceiling < {text} ms p95 ")),
                "{op}: {t}"
            );
            assert_eq!(
                src.matches(&format!("measure_timed(\"{op}\"")).count(),
                1,
                "{op} is measured exactly once"
            );
            assert!(body("fn tier_wasm_checks(").contains(&format!("measure_timed(\"{op}\"")));
            let row = |p95: f64| Measure {
                op: op.into(),
                median_ms: c / 4.0,
                p95_ms: p95,
                runs: WASM_BENCH.runs,
            };
            // at the ceiling is within it; a hair past it is over
            for p95 in [c, c * 0.5] {
                let v = compare(None, &[row(p95)], Mode::Compare);
                assert_eq!((v[0].status, v[0].pass), (Status::Pass, true), "{op} {p95}");
                let base = mg3_base(&[(op, c / 1000.0)]);
                let v = compare(Some(&base), &[row(p95)], Mode::Compare);
                assert_eq!((v[0].status, v[0].pass), (Status::Pass, true), "{op}");
                let v = compare(Some(&base), &[row(p95)], Mode::Record);
                assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true), "{op}");
                let v = not_compared(&[row(p95)]);
                assert_eq!(
                    (v[0].status, v[0].pass),
                    (Status::NotCompared, false),
                    "{op}"
                );
            }
            let over = row(c + 0.001);
            let base = mg3_base(&[(op, c)]);
            for v in [
                compare(None, std::slice::from_ref(&over), Mode::Compare),
                compare(Some(&base), std::slice::from_ref(&over), Mode::Compare),
                compare(None, std::slice::from_ref(&over), Mode::Record),
                not_compared(std::slice::from_ref(&over)),
            ] {
                assert_eq!(
                    (v[0].status, v[0].pass),
                    (Status::OverCeiling, false),
                    "{op}"
                );
            }
        }
        // the bench recipe is the rows' names
        assert_eq!(
            (WASM_BENCH.modules, WASM_BENCH.module_bytes),
            (8, 1_048_576)
        );
        assert_eq!(WASM_BENCH.modules * WASM_BENCH.module_bytes, 8_388_608);
        assert_eq!((WASM_BENCH.claims, WASM_BENCH.body_bytes), (10_000, 1024));
        assert_eq!(WASM_BENCH.deep, 1000);
        assert_eq!(WASM_BENCH.structural_bytes, 12_582_912);
        let (folders, docs, claims) = WASM_BENCH.tree;
        assert!(folders * docs * claims >= WASM_BENCH.deep);
    }

    /// The check-module workloads on a small recipe, two runs each: each row is measured, every
    /// selected block gets an input and a run, the structural read compiles nothing, and the
    /// cached pending read runs no module and gives the uncached rows (asserted inside the tier).
    /// Counts only, never a time. Then, outside the timed rows, a rule's whole budget runs out:
    /// the first 100 blocks use all of their fuel and every later block fails with the rule's
    /// cause, judged without a run.
    #[test]
    fn wck9_small_wasm_workloads_do_the_named_work() {
        rdy_model::seed_ids_for_tests(0x7763_6b39);
        let dir = tempfile::tempdir().expect("tempdir");
        let small = WasmRecipe {
            runs: 2,
            modules: 2,
            module_bytes: 8192,
            claims: 150,
            body_bytes: 96,
            mark_every: 50,
            tree: (2, 2, 10),
            deep: 30,
            structural_bytes: 32_768,
        };
        let mut out = vec![];
        let facts = tier_wasm_checks(&mut out, dir.path(), &small);
        let mut names: Vec<&str> = out.iter().map(|m| m.op.as_str()).collect();
        names.sort();
        let mut want = WASM_OPS.to_vec();
        want.sort();
        assert_eq!(names, want);
        assert!(out.iter().all(|m| m.runs == 2), "{out:?}");
        assert_eq!(
            facts,
            WasmFacts {
                compiled: 2,
                compiled_bytes: 16_384,
                check_runs: 150,
                check_inputs: 150,
                deep_runs: 30,
                deep_inputs: 30,
                deep_capped: 0,
                pending_rows: 3,
                structural_rules: 2,
                structural_bytes: 16_384,
            }
        );
        // at the bench's size, the modules are exact and distinct, two of them load and compile,
        // and the eight fit the structural file
        let bench: Vec<(String, Vec<u8>)> = (0..WASM_BENCH.modules)
            .map(|k| {
                (
                    format!("load-{k}"),
                    guest::bulky(k as u32, WASM_BENCH.module_bytes),
                )
            })
            .collect();
        assert!(bench.iter().all(|(_, m)| m.len() == 1_048_576));
        assert_ne!(bench[0].1, bench[1].1);
        assert!(module_pack("perf-load", &bench).len() + 2 <= WASM_BENCH.structural_bytes);
        let two = dir.path().join("wasm-two");
        pack_project(&two, "perf-two", &module_pack("perf-two", &bench[..2]));
        let (_, compiled) =
            rdy_engine::project_pack_compiled(&two).expect("the bench modules load");
        assert_eq!(compiled.rules().len(), 2);

        // the rule budget: 103 claims, each burning all of a block's fuel
        use rdy_engine::check::module_run::module_runs_on_this_thread_for_tests;
        let proj = dir.path().join("wasm-budget");
        let burn = include_str!("../fixtures/wasm/burn.b64").trim();
        pack_project(
            &proj,
            "perf-budget",
            &format!(
                "name: perf-budget\nversion: \"1\"\nextends: rdy-standard\nrules:\n  - name: burn\n    select: type = claim\n    module: {burn}\n    message: burn fails\n    fix: repair burn\n"
            ),
        );
        let mut r = Rdy::open(&proj).expect("open");
        let ops: Vec<_> = [json!({"op": "create", "type": "doc", "id": "$d", "fields": {"name": "budget", "title": "Budget", "doc_type": "overview"}}),
            json!({"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Claims"}})]
            .into_iter()
            .chain((0..103).map(|k| json!({"op": "create", "type": "claim", "parent": "$s", "body": format!("Claim {k}.")})))
            .collect();
        write(&mut r, "budget", json!(ops)).expect("the claims");
        let st = r.read();
        let scope = Scope::View("budget".into());
        let m = st.materialized(&scope).expect("the view");
        let g = st.graph(&scope).expect("its graph");
        let (empty, none) = (BTreeSet::new(), BTreeMap::new());
        let inputs = rdy_engine::filter::FilterInputs {
            pack: st.pack(),
            m: &m,
            graph: &g,
            areas: st.area_matcher(),
            suspects: &empty,
            tensions: &empty,
            coverage: &none,
        };
        let mut claims: Vec<String> = m
            .iter()
            .filter(|b| b.block_type == "claim")
            .map(|b| b.id.to_string())
            .collect();
        claims.sort();
        let runs = module_runs_on_this_thread_for_tests();
        let scan = rdy_engine::check::evaluate_rules(
            st.pack(),
            inputs,
            m.ids().cloned(),
            rdy_engine::check::Stage::Propose,
        )
        .expect("the scan");
        assert_eq!(
            module_runs_on_this_thread_for_tests() - runs,
            100,
            "the hundredth block ends the rule's fuel; no later block runs"
        );
        let got: Vec<(String, String)> = scan
            .warnings
            .iter()
            .map(|w| (w.block.clone(), w.message.clone()))
            .collect();
        let want: Vec<(String, String)> = claims
            .iter()
            .enumerate()
            .map(|(k, id)| {
                let cause = if k < 100 {
                    "the module used all of its 10000000 fuel"
                } else {
                    "the rule used all of its 1000000000 fuel in this run"
                };
                (
                    id.clone(),
                    format!("rule burn could not judge {id}: {cause}"),
                )
            })
            .collect();
        assert_eq!(got, want);
        assert_eq!((scan.warnings_omitted, scan.blocking_omitted), (0, 0));
        drop(st);
        drop(r);
        rdy_model::unseed_ids_for_tests();
    }

    /// vxs9 (D-5BM47, D-Y1WEY, D-76Y9H): the four vector rows have their fixed p95 ceilings and
    /// the fixed class, state them, and are measured once each in the typical workload only.
    /// Over its ceiling a row fails in every mode, record and not-compared
    /// included; within it, compare passes it with no op baseline, and an op baseline never turns
    /// it into a ratio comparison. Then the workloads run on a small recipe, two runs each:
    /// each row is measured, the briefing scores its 20 covered sources with at most two rows
    /// each and each neighbor once, 21 score none and count 21 skipped, the write receipt scores
    /// its ten created claims, `like` finds linked hits and relevance scores every hit of the
    /// query word. Counts only, never a time. `brief_doc` and its class are unchanged.
    #[test]
    fn vxs9_vector_workloads_are_populated_and_classified() {
        let ceilings = [
            ("brief_vector_neighbors", 50.0, "50"),
            ("write_vector_neighbors", 50.0, "50"),
            ("search_like", 100.0, "100"),
            ("search_relevance", 100.0, "100"),
        ];
        assert_eq!(VECTOR_OPS, ceilings.map(|(op, _, _)| op));
        let src = include_str!("perf.rs");
        let body = |f: &str| {
            let from = src.find(f).expect(f);
            &src[from..from + src[from..].find("\n}\n").expect("its end")]
        };
        assert!(
            body("pub fn run_workload(")
                .contains("tier_vectors(&mut out, dir.path(), &VECTOR_BENCH);"),
            "the typical workload measures the rows on the bench recipe"
        );
        assert!(
            !body("fn run_large_tier(").contains("tier_vectors("),
            "no large-tier variant"
        );
        let tier = body("fn tier_vectors(");
        for call in ["review", "inbox", "queue"] {
            assert!(
                !tier.contains(call),
                "the vector tier runs no {call} operation"
            );
        }
        for (op, c, text) in ceilings {
            assert_eq!(spec_ceiling_ms(op), Some(c), "{op}");
            assert_eq!(target_class(op), Some(TargetClass::FixedCeiling), "{op}");
            assert_ne!(target_class(op), Some(TargetClass::Ceiling), "{op}");
            let t = spec_target(op).unwrap_or_else(|| panic!("{op} has no text"));
            assert!(
                t.starts_with(&format!("fixed ceiling < {text} ms p95 ")),
                "{op}: {t}"
            );
            assert_eq!(
                src.matches(&format!("measure_timed(\"{op}\"")).count(),
                1,
                "{op} is measured exactly once"
            );
            assert!(tier.contains(&format!("measure_timed(\"{op}\"")));
            let row = |p95: f64| Measure {
                op: op.into(),
                median_ms: c / 4.0,
                p95_ms: p95,
                runs: VECTOR_BENCH.runs,
            };
            // at the ceiling is within it; a hair past it is over
            for p95 in [c, c * 0.5] {
                let v = compare(None, &[row(p95)], Mode::Compare);
                assert_eq!((v[0].status, v[0].pass), (Status::Pass, true), "{op} {p95}");
                // an op baseline far below: still no ratio rule
                let base = mg3_base(&[(op, c / 1000.0)]);
                let v = compare(Some(&base), &[row(p95)], Mode::Compare);
                assert_eq!((v[0].status, v[0].pass), (Status::Pass, true), "{op}");
                let v = compare(Some(&base), &[row(p95)], Mode::Record);
                assert_eq!((v[0].status, v[0].pass), (Status::Recorded, true), "{op}");
                let v = not_compared(&[row(p95)]);
                assert_eq!(
                    (v[0].status, v[0].pass),
                    (Status::NotCompared, false),
                    "{op}"
                );
            }
            let over = row(c + 0.001);
            let base = mg3_base(&[(op, c)]);
            for v in [
                compare(None, std::slice::from_ref(&over), Mode::Compare),
                compare(Some(&base), std::slice::from_ref(&over), Mode::Compare),
                compare(None, std::slice::from_ref(&over), Mode::Record),
                compare(Some(&base), std::slice::from_ref(&over), Mode::Record),
                not_compared(std::slice::from_ref(&over)),
            ] {
                assert_eq!(
                    (v[0].status, v[0].pass),
                    (Status::OverCeiling, false),
                    "{op}"
                );
            }
            // no large-tier ceiling: the rows are measured in the typical tier only
            assert_eq!(spec_ceiling_ms(&format!("{op}{LARGE_SUFFIX}")), None);
        }
        // the receipt row times no durable flush; the reads never do
        for op in VECTOR_OPS {
            assert!(!fsync_bound(op), "{op}");
        }
        // brief_doc keeps its class and its ceiling
        assert_eq!(spec_ceiling_ms("brief_doc"), Some(5.0));
        assert_eq!(target_class("brief_doc"), Some(TargetClass::Ceiling));
        // the bench recipe is the rows' texts
        assert_eq!(VECTOR_BENCH.docs * VECTOR_BENCH.claims_per_doc, 10_000);
        assert_eq!(
            VECTOR_BENCH.docs * VECTOR_BENCH.claims_per_doc / VECTOR_BENCH.query_every,
            1000
        );
        assert_eq!((VECTOR_ADVICE_SOURCES, VECTOR_WRITE_SOURCES), (20, 10));
        // the vocabulary words are letters only and distinct, so each can seed
        let words: BTreeSet<String> = (0..VECTOR_BENCH.vocabulary).map(vector_word).collect();
        assert_eq!(words.len(), VECTOR_BENCH.vocabulary);
        assert!(
            words
                .iter()
                .all(|w| w.chars().all(|c| c.is_ascii_lowercase()))
        );
        assert!(!words.contains(VECTOR_QUERY));

        // the workloads on a small recipe
        rdy_model::seed_ids_for_tests(0x7678_7339);
        let dir = tempfile::tempdir().expect("tempdir");
        let small = VectorRecipe {
            runs: 2,
            docs: 4,
            claims_per_doc: 25,
            vocabulary: 40,
            words_per_claim: 6,
            terms: 5,
            query_every: 10,
        };
        let mut out = vec![];
        let facts = tier_vectors(&mut out, dir.path(), &small);
        rdy_model::unseed_ids_for_tests();
        assert_eq!(
            out.iter().map(|m| m.op.as_str()).collect::<Vec<_>>(),
            VECTOR_OPS
        );
        assert!(out.iter().all(|m| m.runs == 2), "{out:?}");
        assert_eq!(facts.corpus, 100, "{facts:?}");
        // the briefing: all 20 sources scored, two rows at most each, each neighbor once
        assert_eq!(facts.brief_skipped, 0, "{facts:?}");
        assert!(facts.brief_rows > 0, "{facts:?}");
        assert!(facts.brief_sources >= 2, "{facts:?}");
        assert!(facts.brief_rows <= 2 * facts.brief_sources, "{facts:?}");
        assert_eq!(facts.brief_blocks, facts.brief_rows, "{facts:?}");
        // 21: no rows, and all 21 skipped
        assert_eq!((facts.wide_skipped, facts.wide_rows), (21, 0), "{facts:?}");
        // the write receipt: ten created claims, three rows at most each
        assert_eq!(facts.write_skipped, 0, "{facts:?}");
        assert!(facts.write_sources >= 2, "{facts:?}");
        assert!(facts.write_rows <= 3 * facts.write_sources, "{facts:?}");
        assert!(facts.write_sources <= VECTOR_WRITE_SOURCES, "{facts:?}");
        // like: hits, some by the shared link; relevance: every hit of the word is scored
        assert!(facts.like_hits > 0 && facts.like_linked > 0, "{facts:?}");
        assert_eq!(facts.relevance_total, 10, "{facts:?}");
        assert_eq!(facts.relevance_scored, 10, "{facts:?}");
    }

    /// The nightly tier (`cargo qa --tier nightly`); the release tier does not build these tests.
    #[cfg(feature = "nightly-tests")]
    mod nightly {
        use super::*;

        #[test]
        fn hf1perf_the_daemon_mcp_ops_have_targets_and_run_on_a_small_project() {
            let dir = tempfile::tempdir().unwrap();
            let proj = dir.path().join("p");
            std::fs::create_dir_all(&proj).unwrap();
            testkit::generate_tree(&proj, 1, 2, 3);
            let mut r = Rdy::open(&proj).unwrap();
            land(&mut r, "work").unwrap();
            r.view_create(&writer(), "va", None, true).unwrap();
            drop(r);
            let ms = daemon_mcp_on_copy(&proj, dir.path());
            for op in ["daemon_mcp_overview", "daemon_read_during_big_write"] {
                assert!(spec_target(op).is_some(), "{op}");
                let m = ms
                    .iter()
                    .find(|m| m.op == op)
                    .unwrap_or_else(|| panic!("{op} missing"));
                assert!(m.median_ms > 0.0, "{op}: {m:?}");
            }
        }

        /// ck10 (D-JQD5X, D-PACK3): the four check ops are reported under their exact names, with no
        /// ceiling, and the queue's fixture builder makes the intended state:
        /// 1,000 durable requests, 500 answered, one eligible independent request for a reviewer.
        /// The test asserts counts, never a duration.
        #[test]
        fn ck10_perf_registry_reports_four_check_ops() {
            assert_eq!(
                CK10_OPS,
                [
                    "check_rules_change",
                    "check_rules_propose",
                    "check_request_case",
                    "check_queue"
                ]
            );
            let baseline: serde_json::Value =
                serde_json::from_str(include_str!("../qa-baseline.json"))
                    .expect("the baseline parses");
            for op in CK10_OPS {
                assert_eq!(spec_ceiling_ms(op), None, "{op} has a ceiling");
                let target = spec_target(op).unwrap_or_else(|| panic!("{op} has no target"));
                assert!(target.starts_with("no spec target: "), "{target}");
                assert!(target.ends_with("(reported; no ceiling)"), "{target}");
                // a recorded run of it passes
                let rec = compare(None, &[m(op, 1.0)], Mode::Record);
                assert_eq!((rec[0].status, rec[0].pass), (Status::Recorded, true));
            }
            // the normal gate: compared against each checked-in class baseline, the four ops are
            // reported and pass, while an unbaselined op and a regressed baselined op still fail
            let classes: BTreeMap<String, Baseline> =
                serde_json::from_value(baseline["classes"].clone()).expect("the classes parse");
            assert!(!classes.is_empty());
            for (class, base) in &classes {
                let measured: Vec<Measure> = CK10_OPS.iter().map(|op| m(op, 1.0)).collect();
                for v in compare(Some(base), &measured, Mode::Compare) {
                    assert_eq!(
                        (v.status, v.pass),
                        (Status::Recorded, true),
                        "{class}: {}",
                        v.op
                    );
                }
                let unbaselined = compare(Some(base), &[m("ck10_not_an_op", 1.0)], Mode::Compare);
                assert_eq!(
                    (unbaselined[0].status, unbaselined[0].pass),
                    (Status::Unbaselined, false),
                    "{class}"
                );
                let (op, old) = base
                    .ops
                    .iter()
                    .find(|(op, _)| target_class(op) == Some(TargetClass::Target))
                    .expect("the class has a targeted op");
                let worse = compare(
                    Some(base),
                    &[m(op, old.median_ms * 10.0 + 100.0)],
                    Mode::Compare,
                );
                assert!(!worse[0].pass, "{class}: {op} {:?}", worse[0].status);
            }
            // the queue's fixture
            rdy_model::seed_ids_for_tests(0x636b_3130);
            let dir = tempfile::tempdir().expect("tempdir");
            let (_proj, r, fx) = coord_project(dir.path(), "check-queue");
            let (engine, reviewer, queue) = check_queue_fixture(r, &fx.section);
            rdy_model::unseed_ids_for_tests();
            assert_eq!(
                (queue.requests, queue.answered, queue.eligible),
                (CHECK_QUEUE_REQUESTS, CHECK_QUEUE_ANSWERED, 1),
                "{queue:?}"
            );
            assert_eq!((CHECK_QUEUE_REQUESTS, CHECK_QUEUE_ANSWERED), (1_000, 500));
            // the leases were released: the eligible request is claimable again, and only it
            assert!(claim_next(&engine, &reviewer, 3).is_some());
            assert!(claim_next(&engine, &reviewer, 3).is_none());
            // the rule project's pack holds the 16 rules and parses
            let pack = check_pack();
            assert_eq!(pack.matches("\n  - name: rule-").count(), CHECK_RULES);
            assert_eq!(CHECK_RULES, 16);
            let (d, r) = crate::fixtures::project();
            drop(r);
            crate::packs::use_pack(d.path(), "perf-checks", &pack, "");
            Rdy::open(d.path()).expect("the pack with its rules loads");
        }
    }
}
