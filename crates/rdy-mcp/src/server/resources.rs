//! ib10: the MCP resources (spec §10.3). Six resources, each the JSON reply of one tool read with
//! `max_tokens: 4000`:
//!
//! | URI | Returns |
//! |---|---|
//! | `rdy://project` | `rdy_overview {}`: two levels of the tree |
//! | `rdy://pack` | `rdy_schema {}` |
//! | `rdy://doc/{id}` | `rdy_read {id}` |
//! | `rdy://view/{name}` | `rdy_view {op: "show", view: name}` |
//! | `rdy://proposal/{id}` | `rdy_read {id}` with `id` a `P-<id>@<n>` or `P-<id>` |
//! | `rdy://inbox` | `rdy_inbox {}` (never acks) |
//!
//! The set is closed. A read needs a claim: `rdy/actor` and `rdy/run` in its `_meta`, or the
//! connection's (D-4PHYQ). `subscribe` and the `subscriptions/listen` filter accept the same
//! URIs and nothing else.
use crate::notify::{Sink, StreamQueue};
use crate::server::RdyServer;
use crate::tools::{self, McpState, session};
use rdy_engine::{E_INTERNAL, E_NOT_FOUND, RdyError, ReadState, Scope};
use rdy_model::BlockId;
use rmcp::{
    ErrorData as McpError,
    model::{
        ListResourceTemplatesResult, ListResourcesResult, ReadResourceResult, Resource,
        ResourceContents, ResourceTemplate, SubscriptionFilter,
    },
    service::{SubscriptionContext, SubscriptionSendError},
};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;

/// The resources with a fixed URI: `(uri, name)`.
pub const RESOURCES: &[(&str, &str)] = &[
    ("rdy://project", "project"),
    ("rdy://pack", "pack"),
    ("rdy://inbox", "inbox"),
];

/// The resources whose URI takes a name or an id: `(uri template, name)`.
pub const TEMPLATES: &[(&str, &str)] = &[
    ("rdy://doc/{id}", "doc"),
    ("rdy://view/{name}", "view"),
    ("rdy://proposal/{id}", "proposal"),
];

/// The mime type of every resource: the tool's JSON reply.
const MIME: &str = "application/json";

/// The token budget every resource read passes to its tool.
const BUDGET: usize = 4000;

fn describe(name: &str) -> &'static str {
    match name {
        "project" => {
            "The project overview: pack, views, landings, open report, coverage and the tree."
        }
        "pack" => "The schema: block types, fields and the write reference.",
        "inbox" => "Your inbox: the events that concern this session. Reading it never acks.",
        "doc" => "One block or doc by id or path, in compact form.",
        "view" => "One view: its owner, changes and state.",
        "proposal" => "One proposal version, P-<id>@<n>, or its latest as P-<id>.",
        _ => "",
    }
}

/// One of the six resources, parsed from its URI.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Res {
    Project,
    Pack,
    Inbox,
    Doc(String),
    View(String),
    Proposal(String),
}

impl Res {
    /// The resource a URI names, or `None` for any URI outside the closed set.
    pub(crate) fn parse(uri: &str) -> Option<Res> {
        match uri {
            "rdy://project" => return Some(Res::Project),
            "rdy://pack" => return Some(Res::Pack),
            "rdy://inbox" => return Some(Res::Inbox),
            _ => {}
        }
        let named = |prefix: &str| uri.strip_prefix(prefix).filter(|rest| !rest.is_empty());
        // a proposal ref is what `rdy_read` routes as one: it is read only as a proposal, and a proposal URI takes nothing else
        if let Some(id) = named("rdy://doc/") {
            return (!rdy_engine::is_proposal_ref(id)).then(|| Res::Doc(id.to_string()));
        }
        if let Some(name) = named("rdy://view/") {
            return Some(Res::View(name.to_string()));
        }
        named("rdy://proposal/")
            .filter(|id| rdy_engine::is_proposal_ref(id))
            .map(|id| Res::Proposal(id.to_string()))
    }

    /// The tool call behind the resource, run for the session in `st`.
    fn read(self, st: &mut McpState) -> Result<Value, RdyError> {
        // the schema tool needs no session; a resource read always does
        session(st)?;
        match self {
            Res::Project => tools::rdy_overview(st, params(json!({"max_tokens": BUDGET}))?),
            Res::Pack => tools::rdy_schema(st, params(json!({}))?),
            Res::Inbox => tools::rdy_inbox(st, params(json!({"max_tokens": BUDGET}))?),
            Res::Doc(id) | Res::Proposal(id) => {
                tools::rdy_read(st, params(json!({"id": id, "max_tokens": BUDGET}))?)
            }
            Res::View(name) => {
                // compiled only for this crate's own tests: a release binary has no hook
                #[cfg(test)]
                if name == "__rdy_test_panic__" {
                    panic!("test hook: deliberate panic in a read")
                }
                crate::view_tools::rdy_view(
                    st,
                    params(json!({"op": "show", "view": name, "max_tokens": BUDGET}))?,
                )
            }
        }
    }
}

/// A tool's parameters from JSON. The values here are built by this file, so a failure is a bug.
fn params<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RdyError> {
    serde_json::from_value(v).map_err(|e| {
        RdyError::new(
            E_INTERNAL,
            format!("a resource read built bad tool parameters: {e}"),
            "report this as a bug in rdy",
        )
    })
}

/// The block a `rdy://doc/{text}` subscription follows (ruling task-11.2): `text` (an id, key or
/// path) resolved in the in-flight scope, else in canon, when that scope holds the block; a
/// `<doc>#<heading-slug>` follows its section. `None` when neither scope holds it. A doc's
/// subscription hears of any block in the doc; any other block's hears of that block only.
pub(crate) fn followed_block(read: &ReadState, text: &str) -> Option<BlockId> {
    let (target, slug) = rdy_engine::section::split_address(text).ok()?;
    [Scope::Inflight, Scope::Canon].iter().find_map(|scope| {
        let id = read.resolve_id(scope, target).ok()?;
        let m = read.materialized(scope).ok()?;
        let root = m.get(&id)?;
        match slug {
            None => Some(id),
            Some(s) => rdy_engine::section::section_by_slug(&m, root, s).ok(),
        }
    })
}

/// The refusal for a URI outside the closed set.
pub(crate) fn unknown(uri: &str) -> McpError {
    McpError::resource_not_found(
        format!(
            "unknown resource {uri}: rdy serves rdy://project, rdy://pack, rdy://doc/{{id}}, rdy://view/{{name}}, rdy://proposal/{{id}} and rdy://inbox"
        ),
        None,
    )
}

/// A tool error as a protocol error. A missing doc, view or proposal is a missing resource; a
/// fault in rdy is an internal error; any other error (a missing session, bad input) is an
/// invalid request.
pub(crate) fn refuse(e: RdyError) -> McpError {
    let data = serde_json::to_value(&e).ok();
    match e.code {
        E_NOT_FOUND => McpError::resource_not_found(e.to_string(), data),
        E_INTERNAL => McpError::internal_error(e.to_string(), data),
        _ => McpError::invalid_request(e.to_string(), data),
    }
}

impl RdyServer {
    pub(crate) fn resources_list() -> ListResourcesResult {
        ListResourcesResult::with_all_items(
            RESOURCES
                .iter()
                .map(|(uri, name)| {
                    Resource::new(*uri, *name)
                        .with_description(describe(name))
                        .with_mime_type(MIME)
                })
                .collect(),
        )
    }

    pub(crate) fn resource_templates_list() -> ListResourceTemplatesResult {
        ListResourceTemplatesResult::with_all_items(
            TEMPLATES
                .iter()
                .map(|(uri, name)| {
                    ResourceTemplate::new(*uri, *name)
                        .with_description(describe(name))
                        .with_mime_type(MIME)
                })
                .collect(),
        )
    }

    /// `resources/read`: the tool behind `uri`, on the blocking pool with the state lock, for the
    /// claim the request states (`claim`), else the connection's.
    pub(crate) async fn resources_read(
        &self,
        uri: String,
        claim: Option<crate::claims::Asked>,
    ) -> Result<ReadResourceResult, McpError> {
        let res = Res::parse(&uri).ok_or_else(|| unknown(&uri))?;
        let value = self
            .blocking("resources/read", false, move |st| {
                crate::claims::call(st, claim.as_ref(), "resources/read", |st| res.read(st))
            })
            .await
            .map_err(refuse)?;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(value.to_string(), uri).with_mime_type(MIME),
        ]))
    }

    /// Legacy `resources/subscribe`: the session's peer becomes its sink. A doc URI is resolved
    /// to the block it follows now; one that names no block is refused as its read is.
    pub(crate) async fn resources_subscribe(
        &self,
        uri: &str,
        peer: rmcp::Peer<rmcp::RoleServer>,
    ) -> Result<(), McpError> {
        let followed = match Res::parse(uri).ok_or_else(|| unknown(uri))? {
            Res::Doc(text) => Some(self.follow(text).await?),
            _ => None,
        };
        self.hub.set_sink(self.hub_sid, Sink::Legacy(peer));
        match followed {
            Some(block) => self.hub.subscribe_doc(self.hub_sid, uri, block),
            None => self.hub.subscribe(self.hub_sid, uri),
        };
        Ok(())
    }

    /// The block `rdy://doc/{text}` follows, on the blocking pool with the state lock:
    /// [`followed_block`], else the root of the resource's own read, whose error refuses the
    /// subscription as it refuses the read (ruling task-11.2).
    async fn follow(&self, text: String) -> Result<BlockId, McpError> {
        let v = self
            .blocking("resources/subscribe", false, move |st| {
                if let Some(b) = followed_block(&st.engine.read(), &text) {
                    return Ok(Value::String(b.to_string()));
                }
                crate::claims::call(st, None, "resources/subscribe", |st| {
                    Ok(Res::Doc(text).read(st)?["id"].clone())
                })
            })
            .await
            .map_err(refuse)?;
        v.as_str()
            .and_then(|id| BlockId::parse(id).ok())
            .ok_or_else(|| {
                McpError::internal_error(
                    format!("a doc subscription resolved to no block id ({v}): report this as a bug in rdy"),
                    None,
                )
            })
    }

    pub(crate) fn resources_unsubscribe(&self, uri: &str) -> Result<(), McpError> {
        Res::parse(uri).ok_or_else(|| unknown(uri))?;
        self.hub.unsubscribe(self.hub_sid, uri);
        Ok(())
    }

    /// The `subscriptions/listen` filter rdy accepts: the requested resource URIs that are known,
    /// a doc URI only when `follows` resolves its text to a block (the listen form of the
    /// refusal `resources/subscribe` gives).
    pub(crate) fn resources_filter(
        requested: &SubscriptionFilter,
        follows: impl Fn(&str) -> bool,
    ) -> SubscriptionFilter {
        let known: Vec<String> = requested
            .resource_subscriptions
            .iter()
            .flatten()
            .filter(|uri| match Res::parse(uri) {
                Some(Res::Doc(text)) => follows(&text),
                Some(_) => true,
                None => false,
            })
            .cloned()
            .collect();
        SubscriptionFilter::builder()
            .resource_subscriptions(known)
            .build()
    }

    /// `subscriptions/listen`: records the accepted URIs and the stream's sink, waits for the
    /// client to cancel, then undoes what the stream changed: the URIs it added and its sink (the
    /// sink before it, such as the legacy peer, is back).
    ///
    /// mht4: an MCP-over-HTTP listen is a session of its own in the hub, under its claim, with a
    /// bounded queue its own task drains ([`deliver`]); it ends at the client's cancel, the
    /// queue's overflow or a failed send, and holds its reservation until then. rmcp sends the
    /// result when this returns, so a send the queue's close interrupted finishes first.
    pub(crate) async fn resources_listen(&self, context: SubscriptionContext) {
        let http = crate::http::listen_of(&context.request_context().extensions);
        let accepted = context
            .accepted()
            .resource_subscriptions
            .clone()
            .unwrap_or_default();
        let mut uris = Vec::new();
        for uri in accepted {
            match Res::parse(&uri) {
                // resolved again: a doc deleted since the filter accepted it is left out
                Some(Res::Doc(text)) => {
                    if let Ok(block) = self.follow(text).await {
                        uris.push((uri, Some(block)));
                    }
                }
                _ => uris.push((uri, None)),
            }
        }
        let Some(((actor, run), reservation)) = http else {
            let listening =
                self.hub
                    .listen(self.hub_sid, Sink::Listen(context.sink().clone()), uris);
            context.cancelled().await;
            self.hub.end_listen(self.hub_sid, listening);
            return;
        };
        let queue = self
            .hub
            .listen_stream(self.hub_sid, &actor, run.as_deref(), uris);
        let interrupted = deliver(&queue, &context).await;
        // the listen's place in the hub and its capacity come back now, however slow its client
        self.hub.disconnect(self.hub_sid);
        drop(reservation);
        if let Some(send) = interrupted {
            tokio::select! {
                biased;
                () = context.cancelled() => {}
                _ = send => {}
            }
        }
    }
}

/// One notification send of a listen that has not finished.
type Sending<'a> = Pin<Box<dyn Future<Output = Result<(), SubscriptionSendError>> + Send + 'a>>;

/// mht4: sends what `queue` holds on the listen's stream, one URI at a time, until the client
/// cancels, the queue closes (its overflow) or a send fails. A send waits while rmcp's bounded
/// channel is full, so a slow client holds the queue, never a spawned task.
///
/// A close that finds a send unfinished returns it. rmcp may hold that notification already, so
/// dropping the send would not take it back, and the listen's result could pass it on the stream.
/// The caller finishes the send before the result.
async fn deliver<'a>(queue: &StreamQueue, context: &'a SubscriptionContext) -> Option<Sending<'a>> {
    loop {
        let next = tokio::select! {
            biased;
            () = context.cancelled() => return None,
            uri = queue.next() => uri,
        };
        let uri = next?;
        let mut send: Sending<'a> = Box::pin(context.sink().notify_resource_updated(uri));
        let sent = tokio::select! {
            biased;
            () = context.cancelled() => return None,
            () = queue.closed() => return Some(send),
            sent = &mut send => sent,
        };
        match sent {
            // the stream's own filter keeps a URI it never accepted: nothing to send
            Ok(())
            | Err(
                SubscriptionSendError::NotificationNotAccepted(_)
                | SubscriptionSendError::UnsupportedNotification(_),
            ) => {}
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ib10_the_closed_set_of_uris() {
        assert_eq!(Res::parse("rdy://project"), Some(Res::Project));
        assert_eq!(Res::parse("rdy://pack"), Some(Res::Pack));
        assert_eq!(Res::parse("rdy://inbox"), Some(Res::Inbox));
        assert_eq!(Res::parse("rdy://doc/d-1"), Some(Res::Doc("d-1".into())));
        assert_eq!(
            Res::parse("rdy://view/work"),
            Some(Res::View("work".into()))
        );
        assert_eq!(
            Res::parse("rdy://proposal/P-1a2b@2"),
            Some(Res::Proposal("P-1a2b@2".into()))
        );
        // a doc path may start with `P-`: only a real proposal ref (`P-`, 4 to 64 hex digits) is a proposal
        assert_eq!(
            Res::parse("rdy://doc/P-plan"),
            Some(Res::Doc("P-plan".into()))
        );
        assert_eq!(Res::parse("rdy://doc/P-1"), Some(Res::Doc("P-1".into())));
        for no in [
            "rdy://doc/",
            "rdy://view/",
            "rdy://proposal/",
            "rdy://nope",
            "rdy://inbox/x",
            // a proposal URI takes a proposal id only, a doc URI never takes one
            "rdy://proposal/d-XXXX",
            "rdy://proposal/p-1",
            "rdy://proposal/P-plan",
            "rdy://proposal/P-1",
            "rdy://doc/P-1a2b",
            "rdy://doc/P-1a2b@2",
            "file:///etc",
            "",
        ] {
            assert_eq!(Res::parse(no), None, "{no}");
        }
    }

    #[test]
    fn ib10_the_listen_filter_keeps_known_uris_only() {
        let requested = SubscriptionFilter::builder()
            .tools_list_changed()
            .resource_subscriptions(["rdy://inbox", "file:///etc", "rdy://doc/d-1"])
            .build();
        let accepted = RdyServer::resources_filter(&requested, |_| true);
        assert_eq!(
            accepted.resource_subscriptions,
            Some(vec!["rdy://inbox".to_string(), "rdy://doc/d-1".to_string()])
        );
        assert_eq!(accepted.tools_list_changed, None);
    }

    fn server() -> (tempfile::TempDir, RdyServer) {
        let dir = tempfile::tempdir().unwrap();
        let rdy = rdy_engine::Rdy::init(dir.path(), "rdy-standard").unwrap();
        let engine = std::sync::Arc::new(rdy_engine::engine::Local::new(rdy));
        (
            dir,
            RdyServer::new(engine, None, crate::notify::NotifyHub::new()),
        )
    }

    async fn open_session(server: &RdyServer) {
        let p = crate::tools::SessionParams {
            actor: "agent:a".into(),
            run: Some("r".into()),
            role: "writer".into(),
            view: None,
            areas: None,
            harness_session: None,
            profile: None,
        };
        let out = server.run("rdy_session", Ok(p), tools::rdy_session).await;
        assert_ne!(out.is_error, Some(true), "{out:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ib10_a_panic_in_a_read_is_an_internal_error_and_the_server_lives() {
        let (_d, server) = server();
        open_session(&server).await;
        let e = server
            .resources_read("rdy://view/__rdy_test_panic__".into(), None)
            .await
            .unwrap_err();
        assert_eq!(e.code, rmcp::model::ErrorCode::INTERNAL_ERROR, "{e:?}");
        assert!(
            e.message.contains("E_INTERNAL") && e.message.contains("deliberate panic"),
            "{e:?}"
        );
        // the state lock is usable and the next read answers
        let ok = server.resources_read("rdy://project".into(), None).await;
        assert!(ok.is_ok(), "{ok:?}");
    }

    #[test]
    fn ib10_an_internal_error_is_an_internal_error_not_an_invalid_request() {
        use rmcp::model::ErrorCode;
        let e = |code: &'static str| RdyError::new(code, "m", "f");
        assert_eq!(refuse(e(E_INTERNAL)).code, ErrorCode::INTERNAL_ERROR);
        assert_eq!(refuse(e(E_NOT_FOUND)).code, ErrorCode::RESOURCE_NOT_FOUND);
        assert_eq!(refuse(e("E_NO_SESSION")).code, ErrorCode::INVALID_REQUEST);
        assert_eq!(refuse(e("E_BAD_INPUT")).code, ErrorCode::INVALID_REQUEST);
    }

    #[test]
    fn ib11_the_listen_filter_drops_a_doc_uri_that_names_no_block() {
        let requested = SubscriptionFilter::builder()
            .resource_subscriptions(["rdy://inbox", "rdy://doc/no/such", "rdy://doc/ops"])
            .build();
        let accepted = RdyServer::resources_filter(&requested, |text| text == "ops");
        assert_eq!(
            accepted.resource_subscriptions,
            Some(vec!["rdy://inbox".to_string(), "rdy://doc/ops".to_string()])
        );
    }

    #[test]
    fn ib11_a_doc_uri_follows_the_block_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut rdy = rdy_engine::Rdy::init(dir.path(), "rdy-standard").unwrap();
        let human = rdy_engine::Session::human("human:qa".into(), rdy_model::Role::Writer).unwrap();
        let w = rdy
            .write(
                &human,
                rdy_engine::WriteRequest {
                    view: "work".into(),
                    ops: serde_json::from_value(json!([
                        {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "ops", "title": "Ops", "doc_type": "page"}},
                        {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
                        {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "Ops holds."}
                    ]))
                    .unwrap(),
                    justification: None,
                    message: String::new(),
                },
            )
            .unwrap();
        let id = |k: &str| BlockId::parse(&w.created[k]).unwrap();
        let (doc, section, claim) = (id("$d"), id("$s"), id("$c"));
        let read = rdy.read();
        // in flight (the view is not landed): an id, a path and a heading slug resolve
        assert_eq!(followed_block(&read, &doc.to_string()), Some(doc.clone()));
        assert_eq!(followed_block(&read, "ops"), Some(doc));
        assert_eq!(followed_block(&read, &claim.to_string()), Some(claim));
        assert_eq!(followed_block(&read, "ops#rules"), Some(section));
        // a path no scope holds, and a well-formed id of no block, follow nothing
        assert_eq!(followed_block(&read, "no/such"), None);
        assert_eq!(followed_block(&read, "c-ZZZZZ"), None);
    }
}
