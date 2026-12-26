//! The instructions op (ain4, D-A8N0E, D-FPHWP): `{full?, load?, profiles?}` is one public
//! instructions call, this project and the person layer merged, as `rdy_instructions` answers
//! it, each complete ruleset with the caller's session value. It takes no value, so it counts no
//! miss; it marks what it delivered for the caller's session. `{load?, profiles?, part: true,
//! counts?}` is the private form a host's reader of the person layer sends
//! ([`crate::instructions`]): this store's own canon as the person layer, never another source,
//! and it marks no call complete. Its `counts` are the person misses of the caller's call,
//! counted here for each ruleset that contribution holds.
use super::*;
use rdy_engine::instructions::{self, Caller, Layer, LoadRequest};
use rdy_engine::kungfu_counts::Observation;
use rdy_engine::kungfu_session::SessionValues;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InstructionsArgs {
    load: Option<Vec<String>>,
    profiles: Option<Vec<String>>,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    part: bool,
    counts: Option<Vec<Observation>>,
}

pub(super) fn instructions(cx: &OpContext, a: InstructionsArgs) -> Result<Value, RdyError> {
    let load = LoadRequest::parse(&a.load.unwrap_or_default())?
        .with_profiles(&a.profiles.unwrap_or_default())?;
    let state = cx.engine.read();
    let caller = Caller {
        actor: cx.session.actor.clone(),
        run: cx.session.run.clone(),
    };
    if a.part {
        let part = instructions::collect(&state, Layer::Person, &load)?;
        if let Some(counts) = &a.counts {
            instructions::count_person(&cx.engine.root().join(".rdy"), &part, &caller, counts);
        }
        return Ok(json!({ "contribution": part }));
    }
    if a.counts.is_some() {
        return Err(RdyError::new(
            rdy_engine::E_BAD_INPUT,
            "counts go with part only",
            "drop counts",
        ));
    }
    let load = load.with_full(a.full);
    let root = cx.engine.root();
    let values = SessionValues::open(&root.join(".rdy"))?;
    let host = cx.engine.person_host();
    let delivered = instructions::deliver_valued(
        Some((&state, &root)),
        &load,
        &caller,
        host.as_deref(),
        &values,
    )?;
    drop(state);
    let bytes = delivered.reply.to_json()?;
    let reply = serde_json::from_slice(&bytes).map_err(|e| {
        RdyError::new(
            rdy_engine::E_INTERNAL,
            format!("an instructions reply did not serialize: {e}"),
            "report this as a bug in rdy",
        )
    })?;
    if let Some(sessions) = cx.engine.instruction_sessions() {
        for v in &delivered.valued {
            sessions.mark_delivered(&caller, &v.handle, &v.value);
        }
    }
    Ok(reply)
}
