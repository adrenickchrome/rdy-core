//! The "needs you" queue: the item shape and its card.
//!
//! One item is one thing that waits for a person. The item shape is the same on every surface
//! (D-JV6Z8): the queue lists items, and each item carries its card. This module holds the
//! shape ([`item`]) and the card that renders it ([`card`]). It is pure: it formats what the
//! queue computes and reads no store.
//!
//! The queue ([`queue`]) is built from five parts: batches and their exceptions (`queue`),
//! re-affirmation cards ([`reaffirm`]), open questions (`questions`), tensions that need a person
//! (`tensions`) and snoozes (`snooze`).
//!
//! Adopt cards ([`adopt`], repo links) are built beside these parts but are internal for now: the
//! queue does not list them until their answer path exists.
//!
//! The card layout follows cd-W4XVS (one item) and cd-2J1WR (a batch and its exceptions). The
//! module docs of [`card`] give the layout and the cut rule.

pub mod adopt;
pub mod card;
pub mod item;
pub mod plan;
mod questions;
pub mod queue;
pub mod reaffirm;
mod snooze;
mod tensions;

pub use adopt::{ADOPT_LABEL, ADOPT_REF_PREFIX, KEEP_PIN_LABEL, adopt_ref, is_adopt_ref};
pub use card::{CARD_DEFAULT_TOKENS, CARD_MAX_TOKENS, card_hash, render, render_checked};
pub use item::{
    AnsweredPending, BaseStatus, ExceptionKind, Fact, Item, ItemKind, ItemOption, Recommended,
    RemovalCard, age,
};
pub use plan::{DeferralBinding, PlanCardBinding};
pub use queue::{
    APPROVE_REASON, APPROVE_REASON_BESIDE, APPROVE_REASON_CARDS, NotReady, Pending, PendingCounts,
    PendingQuery, REAFFIRMS_FACT,
};
pub use reaffirm::{HOLD_LABEL, KEEP_LABEL, REAFFIRM_WHY, ReaffirmMember, ReaffirmSuspect};
