//! ib10: the hub of connected MCP sessions: who is connected, who they are (`rdy_session`) and
//! which resources they subscribed to. The hub only records and sends. Which session to tell about
//! which event is the caller's decision (the daemon, Task 11): it reads [`NotifyHub::targets`] and
//! calls [`NotifyHub::notify`].
//!
//! A notification is best effort (spec §10.3): the send runs on the tokio runtime that was current
//! when the session connected, and a failed send is dropped. The inbox is the reliable path.
use rdy_model::BlockId;
use rmcp::model::ResourceUpdatedNotificationParam;
use rmcp::service::SubscriptionSink;
use rmcp::{Peer, RoleServer};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

/// mht4: the resource invalidations one HTTP listen keeps queued for its stream.
pub const MAX_QUEUED: usize = 64;

/// mht4: the queue of one MCP-over-HTTP listen. A notification only queues its URI; the
/// listen's own task sends it on its stream, one at a time, so a slow client holds at most
/// [`MAX_QUEUED`] URIs here and spawns nothing. A URI already queued is not queued twice. When
/// [`MAX_QUEUED`] distinct URIs wait, the next one closes the queue, and its stream ends: the
/// client reads the resources again when it listens again.
#[derive(Debug, Default)]
pub struct StreamQueue {
    state: Mutex<Queued>,
    wake: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct Queued {
    uris: VecDeque<String>,
    closed: bool,
}

impl StreamQueue {
    fn state(&self) -> std::sync::MutexGuard<'_, Queued> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Queues `uri`, unless it waits already. A full queue closes instead.
    pub fn push(&self, uri: &str) {
        let mut q = self.state();
        if q.closed || q.uris.iter().any(|u| u == uri) {
            return;
        }
        if q.uris.len() >= MAX_QUEUED {
            q.closed = true;
            q.uris.clear();
        } else {
            q.uris.push_back(uri.to_string());
        }
        drop(q);
        self.wake.notify_waiters();
    }

    /// Closes the queue: its stream ends at its next step.
    pub fn close(&self) {
        let mut q = self.state();
        q.closed = true;
        q.uris.clear();
        drop(q);
        self.wake.notify_waiters();
    }

    /// The URIs waiting now.
    pub fn len(&self) -> usize {
        self.state().uris.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// The next URI to send, once one waits; `None` once the queue is closed.
    pub async fn next(&self) -> Option<String> {
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            {
                let mut q = self.state();
                if q.closed {
                    return None;
                }
                if let Some(uri) = q.uris.pop_front() {
                    return Some(uri);
                }
            }
            woken.await;
        }
    }

    /// Returns once the queue is closed.
    pub async fn closed(&self) {
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.is_closed() {
                return;
            }
            woken.await;
        }
    }
}

/// Where a session's notifications go.
#[derive(Clone, Debug)]
pub enum Sink {
    /// A client on the legacy lifecycle: `resources/subscribe` and notifications on its peer.
    Legacy(Peer<RoleServer>),
    /// A client on `subscriptions/listen`: the stream's filter-enforcing sink.
    Listen(SubscriptionSink),
    /// mht4: one MCP-over-HTTP listen: its bounded queue, which its own stream drains.
    Stream(Arc<StreamQueue>),
    /// No way to reach the session (yet).
    None,
    /// A sink whose sends never finish; the probe counts them.
    #[cfg(test)]
    Stall(Arc<StallProbe>),
    /// A sink the hub's unit tests tell apart; it sends nothing.
    #[cfg(test)]
    Test(u32),
}

/// Counts the sends of a stalled test sink.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct StallProbe {
    pub started: std::sync::atomic::AtomicUsize,
    pub cancelled: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl StallProbe {
    async fn send(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        struct Guard<'a>(&'a StallProbe);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.cancelled.fetch_add(1, SeqCst);
            }
        }
        self.started.fetch_add(1, SeqCst);
        let _g = Guard(self);
        std::future::pending::<()>().await;
        true
    }
}

/// One session as the hub knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub sid: u64,
    pub actor: Option<String>,
    pub run: Option<String>,
    pub uris: BTreeSet<String>,
    /// The block each subscribed `rdy://doc/{id}` URI follows, resolved when it subscribed
    /// (ruling task-11.2): a path or key names its block, so the daemon matches writes by id.
    pub docs: BTreeMap<String, BlockId>,
}

struct Conn {
    sink: Sink,
    /// The runtime current at `connect`; the sink's one pump runs on it.
    runtime: Option<tokio::runtime::Handle>,
    /// The bounded queue of a Legacy or Listen sink, drained by its one pump.
    pump: Option<Arc<StreamQueue>>,
    actor: Option<String>,
    run: Option<String>,
    uris: BTreeSet<String>,
    docs: BTreeMap<String, BlockId>,
}

impl Conn {
    /// Makes `sink` the sink: the old pump stops first, then a Legacy or Listen sink gets one
    /// bounded queue and one pump on the connection's runtime. Returns the replaced sink.
    fn install(&mut self, sink: Sink) -> Sink {
        if let Some(old) = self.pump.take() {
            old.close();
        }
        if let (Some(rt), true) = (&self.runtime, has_pump(&sink)) {
            let queue = Arc::new(StreamQueue::default());
            rt.spawn(run_pump(Arc::clone(&queue), sink.clone()));
            self.pump = Some(queue);
        }
        std::mem::replace(&mut self.sink, sink)
    }

    fn new() -> Conn {
        Conn {
            sink: Sink::None,
            runtime: None,
            pump: None,
            actor: None,
            run: None,
            uris: BTreeSet::new(),
            docs: BTreeMap::new(),
        }
    }
}

/// What a `subscriptions/listen` stream changed in the hub (`NotifyHub::listen`).
#[derive(Debug)]
pub struct Listening {
    added: Vec<String>,
    prev: Sink,
}

/// The sessions connected to one server (one project's daemon, or one stdio process), and the
/// session settings they saved (D-4PHYQ).
#[derive(Default)]
pub struct NotifyHub {
    conns: Mutex<BTreeMap<u64, Conn>>,
    claims: crate::claims::Registry,
    elicitation: crate::elicitation::Registry,
}

impl NotifyHub {
    pub fn new() -> Arc<NotifyHub> {
        Arc::new(NotifyHub::default())
    }

    /// A hub whose saved session settings are `claims`: a test sets the registry's clock.
    pub fn with_claims(claims: crate::claims::Registry) -> Arc<NotifyHub> {
        Arc::new(NotifyHub {
            conns: Mutex::default(),
            claims,
            elicitation: Default::default(),
        })
    }

    /// A hub whose waiting cards are `elicitation`: a test sets the registry's clock.
    pub fn with_elicitation(elicitation: crate::elicitation::Registry) -> Arc<NotifyHub> {
        Arc::new(NotifyHub {
            conns: Mutex::default(),
            claims: Default::default(),
            elicitation,
        })
    }

    /// The session settings of this server, by actor and run.
    pub fn claims(&self) -> &crate::claims::Registry {
        &self.claims
    }

    /// The cards waiting for a person's answer on this server (D-6M0AF).
    pub fn elicitation(&self) -> &crate::elicitation::Registry {
        &self.elicitation
    }

    fn conns(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Conn>> {
        self.conns.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records where session `sid` can be reached, and makes the session known: the one call
    /// that adds a session, made when it starts, before its first request. The runtime current
    /// now is the one sends use. A session that is already known keeps its identity and
    /// subscriptions. Every other call leaves an unknown session unknown, so a call still in
    /// flight when the session ended (`disconnect`) never brings it back.
    pub fn connect(&self, sid: u64, sink: Sink) {
        let runtime = tokio::runtime::Handle::try_current().ok();
        let mut conns = self.conns();
        let c = conns.entry(sid).or_insert_with(Conn::new);
        c.runtime = runtime;
        c.install(sink);
    }

    /// Sets where the known session `sid` is reached, and returns the sink it replaces (`None`
    /// for an unknown session, which stays unknown).
    pub fn set_sink(&self, sid: u64, sink: Sink) -> Option<Sink> {
        let mut conns = self.conns();
        let c = conns.get_mut(&sid)?;
        Some(c.install(sink))
    }

    /// Records who the known session `sid` is (`rdy_session`).
    pub fn identify(&self, sid: u64, actor: &str, run: Option<&str>) {
        if let Some(c) = self.conns().get_mut(&sid) {
            c.actor = Some(actor.to_string());
            c.run = run.map(str::to_string);
        }
    }

    /// Subscribes the known session `sid` to `uri`. True when it was not subscribed yet.
    pub fn subscribe(&self, sid: u64, uri: &str) -> bool {
        self.conns()
            .get_mut(&sid)
            .is_some_and(|c| c.uris.insert(uri.to_string()))
    }

    /// Subscribes the known session `sid` to the doc resource `uri`, which follows block `block`
    /// (the URI's id, key or path, resolved by the caller). True when it was not subscribed yet.
    pub fn subscribe_doc(&self, sid: u64, uri: &str, block: BlockId) -> bool {
        let mut conns = self.conns();
        let Some(c) = conns.get_mut(&sid) else {
            return false;
        };
        c.docs.insert(uri.to_string(), block);
        c.uris.insert(uri.to_string())
    }

    /// Starts a `subscriptions/listen` stream of session `sid`: subscribes it to `uris` (each
    /// with the block a doc URI follows) and makes `sink` its sink. The returned `Listening`
    /// holds what `end_listen` undoes: the URIs the stream added and the sink it replaced.
    pub fn listen(&self, sid: u64, sink: Sink, uris: Vec<(String, Option<BlockId>)>) -> Listening {
        let added = uris
            .into_iter()
            .filter_map(|(uri, block)| {
                let new = match block {
                    Some(b) => self.subscribe_doc(sid, &uri, b),
                    None => self.subscribe(sid, &uri),
                };
                new.then_some(uri)
            })
            .collect();
        let prev = self.set_sink(sid, sink).unwrap_or(Sink::None);
        Listening { added, prev }
    }

    /// Ends a listen stream of session `sid`: removes only the URIs the stream added, so a URI
    /// the session subscribed to before (`resources/subscribe`) stays, and gives back the sink
    /// the stream replaced.
    pub fn end_listen(&self, sid: u64, l: Listening) {
        for uri in &l.added {
            self.unsubscribe(sid, uri);
        }
        self.set_sink(sid, l.prev);
    }

    pub fn unsubscribe(&self, sid: u64, uri: &str) {
        if let Some(c) = self.conns().get_mut(&sid) {
            c.uris.remove(uri);
            c.docs.remove(uri);
        }
    }

    /// mht4: makes the MCP-over-HTTP listen `sid` known, as one session of its own: the claim
    /// `actor` and `run`, the accepted `uris` (each with the block a doc URI follows) and a new
    /// bounded queue as its sink. The listen's own task drains the queue, and `disconnect`
    /// ends it. Two listens of one claim are two sessions; neither replaces the other.
    pub fn listen_stream(
        &self,
        sid: u64,
        actor: &str,
        run: Option<&str>,
        uris: Vec<(String, Option<BlockId>)>,
    ) -> Arc<StreamQueue> {
        let queue = Arc::new(StreamQueue::default());
        let mut c = Conn::new();
        c.sink = Sink::Stream(Arc::clone(&queue));
        c.actor = Some(actor.to_string());
        c.run = run.map(str::to_string);
        for (uri, block) in uris {
            if let Some(b) = block {
                c.docs.insert(uri.clone(), b);
            }
            c.uris.insert(uri);
        }
        if let Some(old) = self.conns().insert(sid, c) {
            old.close();
        }
        queue
    }

    /// The invalidations HTTP listen `sid` holds queued, while its stream is open.
    pub fn queued(&self, sid: u64) -> Option<usize> {
        let conns = self.conns();
        let c = conns.get(&sid)?;
        let q = match &c.sink {
            Sink::Stream(q) => q,
            _ => c.pump.as_ref()?,
        };
        (!q.is_closed()).then(|| q.len())
    }

    /// Forgets session `sid`: its identity, subscriptions and sink. An HTTP listen's queue
    /// closes with it.
    pub fn disconnect(&self, sid: u64) {
        if let Some(c) = self.conns().remove(&sid) {
            c.close();
        }
    }

    /// The (actor, run) of every identified session subscribed to `uri`, sorted and distinct:
    /// what the daemon's writer reads per write, without cloning any session's subscriptions.
    pub fn subscribers(&self, uri: &str) -> Vec<(String, Option<String>)> {
        let mut out: Vec<(String, Option<String>)> = self
            .conns()
            .values()
            .filter(|c| c.uris.contains(uri))
            .filter_map(|c| Some((c.actor.clone()?, c.run.clone())))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Every session the hub knows, in session order.
    pub fn targets(&self) -> Vec<Target> {
        self.conns()
            .iter()
            .map(|(sid, c)| Target {
                sid: *sid,
                actor: c.actor.clone(),
                run: c.run.clone(),
                uris: c.uris.clone(),
                docs: c.docs.clone(),
            })
            .collect()
    }

    /// Tells session `sid` that `uri` changed. It only queues the URI on the session's bounded
    /// queue (an HTTP listen's, or the pump queue of a Legacy or Listen sink) and never waits
    /// on a client. A session with no queue gets nothing.
    pub fn notify(&self, sid: u64, uri: &str) {
        let conns = self.conns();
        let Some(c) = conns.get(&sid) else { return };
        match &c.sink {
            Sink::Stream(q) => q.push(uri),
            _ => {
                if let Some(q) = &c.pump {
                    q.push(uri);
                }
            }
        }
    }
}

impl Conn {
    /// Ends the sink's stream or pump; a send in flight is cancelled.
    fn close(&self) {
        if let Sink::Stream(q) = &self.sink {
            q.close();
        }
        if let Some(q) = &self.pump {
            q.close();
        }
    }
}

/// True when `sink` is sent to by a pump.
fn has_pump(sink: &Sink) -> bool {
    match sink {
        Sink::Legacy(_) | Sink::Listen(_) => true,
        Sink::Stream(_) | Sink::None => false,
        #[cfg(test)]
        Sink::Stall(_) => true,
        #[cfg(test)]
        Sink::Test(_) => false,
    }
}

/// The one sender of a connection: sends the queued URIs one at a time. A failed send closes
/// the queue, and so does a full queue or `disconnect`, which also cancels a send in flight.
async fn run_pump(queue: Arc<StreamQueue>, sink: Sink) {
    while let Some(uri) = queue.next().await {
        let send = async {
            match &sink {
                Sink::Legacy(peer) => peer
                    .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
                    .await
                    .is_ok(),
                Sink::Listen(sink) => sink.notify_resource_updated(uri).await.is_ok(),
                #[cfg(test)]
                Sink::Stall(probe) => probe.send().await,
                _ => true,
            }
        };
        tokio::select! {
            ok = send => {
                if !ok {
                    queue.close();
                    return;
                }
            }
            () = queue.closed() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ib10_the_hub_records_identity_and_subscriptions() {
        let hub = NotifyHub::new();
        hub.connect(7, Sink::None);
        hub.identify(7, "agent:a", Some("r1"));
        hub.subscribe(7, "rdy://inbox");
        hub.subscribe(7, "rdy://pack");
        hub.unsubscribe(7, "rdy://pack");
        hub.connect(3, Sink::None);
        hub.subscribe(3, "rdy://pack");
        let t = hub.targets();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].sid, 3);
        assert_eq!(t[0].actor, None);
        assert_eq!(t[1].sid, 7);
        assert_eq!(t[1].actor.as_deref(), Some("agent:a"));
        assert_eq!(t[1].run.as_deref(), Some("r1"));
        assert_eq!(
            t[1].uris.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["rdy://inbox"]
        );
        // a second connect keeps who the session is and what it subscribed to
        hub.connect(7, Sink::None);
        assert_eq!(hub.targets()[1].uris.len(), 1);
        hub.disconnect(7);
        assert_eq!(hub.targets().len(), 1);
        // a notify to a session with no sink or an unknown session does nothing
        hub.notify(7, "rdy://inbox");
        hub.notify(3, "rdy://pack");
    }

    /// Final review fix round 1 (Minor 5): an `rdy_session` or a subscribe still in flight when
    /// the session ended never brings it back into the hub.
    #[test]
    fn ib10_a_late_call_after_disconnect_does_not_bring_the_session_back() {
        let hub = NotifyHub::new();
        hub.connect(7, Sink::None);
        hub.identify(7, "agent:a", Some("r1"));
        hub.disconnect(7);
        hub.identify(7, "agent:a", Some("r1"));
        hub.subscribe(7, "rdy://inbox");
        hub.subscribe_doc(7, "rdy://doc/ops", BlockId::parse("d-AAAAA").unwrap());
        assert_eq!(hub.targets(), vec![]);
    }

    /// The sink of session `sid`, as the tests tell it apart: `Some(n)` for `Sink::Test(n)`.
    fn test_sink(hub: &NotifyHub, sid: u64) -> Option<u32> {
        match hub.conns().get(&sid).map(|c| &c.sink) {
            Some(Sink::Test(n)) => Some(*n),
            _ => None,
        }
    }

    /// Final review fix round 1 (Minor 6): the end of a listen stream gives back the sink it
    /// replaced (the legacy peer) and removes only the URIs the stream added.
    #[test]
    fn ib10_a_listen_stream_end_keeps_the_legacy_sink_and_subscriptions() {
        let hub = NotifyHub::new();
        hub.connect(7, Sink::Test(1));
        hub.subscribe(7, "rdy://pack");
        let d = BlockId::parse("d-AAAAA").unwrap();
        let l = hub.listen(
            7,
            Sink::Test(2),
            vec![
                ("rdy://pack".into(), None),
                ("rdy://inbox".into(), None),
                ("rdy://doc/ops".into(), Some(d)),
            ],
        );
        assert_eq!(test_sink(&hub, 7), Some(2));
        assert_eq!(hub.targets()[0].uris.len(), 3);
        hub.end_listen(7, l);
        assert_eq!(test_sink(&hub, 7), Some(1), "the legacy sink is back");
        let t = hub.targets();
        assert_eq!(
            t[0].uris.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["rdy://pack"],
            "the legacy subscription stays"
        );
        assert!(t[0].docs.is_empty());
    }

    /// mht4: an HTTP listen's queue keeps each waiting URI once, and a distinct URI past
    /// [`MAX_QUEUED`] closes it; a listen is its own session and ends with `disconnect`.
    #[tokio::test(flavor = "current_thread")]
    async fn mht4_a_stream_queue_coalesces_and_closes_when_full() {
        let hub = NotifyHub::new();
        let q = hub.listen_stream(9, "agent:a", Some("a1"), vec![("rdy://inbox".into(), None)]);
        assert_eq!(
            hub.subscribers("rdy://inbox"),
            vec![("agent:a".into(), Some("a1".into()))]
        );
        for _ in 0..10 {
            hub.notify(9, "rdy://inbox");
        }
        assert_eq!(hub.queued(9), Some(1));
        assert_eq!(q.next().await.as_deref(), Some("rdy://inbox"));
        for n in 0..MAX_QUEUED {
            hub.notify(9, &format!("rdy://view/v{n}"));
        }
        assert_eq!(hub.queued(9), Some(MAX_QUEUED));
        hub.notify(9, "rdy://view/v0");
        assert_eq!(hub.queued(9), Some(MAX_QUEUED), "a repeat still coalesces");
        hub.notify(9, "rdy://view/over");
        assert_eq!(hub.queued(9), None, "the next distinct URI closes it");
        assert_eq!(q.next().await, None);
        q.closed().await;
        hub.disconnect(9);
        assert!(hub.targets().is_empty());
    }

    #[test]
    fn ib11_the_writer_lists_only_the_identified_subscribers_of_a_uri() {
        let hub = NotifyHub::new();
        for sid in [1, 2, 3, 4] {
            hub.connect(sid, Sink::None);
        }
        hub.identify(1, "agent:b", Some("b"));
        hub.identify(2, "agent:a", Some("a"));
        hub.identify(3, "agent:a", Some("a"));
        for sid in [1, 2, 3, 4] {
            hub.subscribe(sid, "rdy://inbox");
        }
        hub.subscribe(1, "rdy://pack");
        hub.unsubscribe(1, "rdy://inbox");
        assert_eq!(
            hub.subscribers("rdy://inbox"),
            vec![("agent:a".to_string(), Some("a".to_string()))],
            "one entry per (actor, run); an unidentified session has none"
        );
    }

    #[test]
    fn ib11_a_doc_subscription_keeps_the_block_it_follows() {
        let hub = NotifyHub::new();
        let d = BlockId::parse("d-AAAAA").unwrap();
        hub.connect(4, Sink::None);
        hub.subscribe_doc(4, "rdy://doc/ops", d.clone());
        let t = hub.targets();
        assert!(t[0].uris.contains("rdy://doc/ops"));
        assert_eq!(t[0].docs.get("rdy://doc/ops"), Some(&d));
        hub.unsubscribe(4, "rdy://doc/ops");
        let t = hub.targets();
        assert!(t[0].uris.is_empty() && t[0].docs.is_empty());
    }

    fn stall() -> (Arc<StallProbe>, Sink) {
        let p = Arc::new(StallProbe::default());
        (Arc::clone(&p), Sink::Stall(p))
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    fn count(a: &std::sync::atomic::AtomicUsize) -> usize {
        a.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r62010_stalled_sink_has_one_pump_and_sixty_four_rows() {
        let hub = NotifyHub::new();
        let (probe, sink) = stall();
        hub.connect(1, Sink::None);
        hub.set_sink(1, sink);
        hub.notify(1, "rdy://first");
        settle().await;
        assert_eq!(count(&probe.started), 1);
        for n in 0..MAX_QUEUED {
            hub.notify(1, &format!("rdy://view/v{n}"));
        }
        settle().await;
        assert_eq!(
            count(&probe.started),
            1,
            "one send in flight, no task per notify"
        );
        assert_eq!(hub.queued(1), Some(MAX_QUEUED));
        hub.notify(1, "rdy://view/over");
        assert_eq!(
            hub.queued(1),
            None,
            "the 65th distinct URI closes the stream"
        );
        settle().await;
        assert_eq!(count(&probe.cancelled), 1, "the pump and its send end");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r62010_repeated_uri_coalesces_without_losing_next_update() {
        let hub = NotifyHub::new();
        let (probe, sink) = stall();
        hub.connect(1, Sink::None);
        hub.set_sink(1, sink);
        hub.notify(1, "rdy://a");
        settle().await;
        for _ in 0..5 {
            hub.notify(1, "rdy://b");
        }
        assert_eq!(hub.queued(1), Some(1), "repeats of a pending URI coalesce");
        assert_eq!(count(&probe.started), 1);
        // the pending row is taken once the send of `a` ends; a later update queues again
        let q = Arc::new(StreamQueue::default());
        q.push("rdy://b");
        q.push("rdy://b");
        assert_eq!(q.next().await.as_deref(), Some("rdy://b"));
        q.push("rdy://b");
        assert_eq!(q.len(), 1, "after its send began, the URI queues again");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r62010_disconnect_cancels_a_pending_send() {
        let hub = NotifyHub::new();
        let (probe, sink) = stall();
        hub.connect(1, Sink::None);
        hub.set_sink(1, sink);
        hub.notify(1, "rdy://a");
        hub.notify(1, "rdy://b");
        settle().await;
        assert_eq!(count(&probe.started), 1);
        hub.disconnect(1);
        settle().await;
        assert_eq!(count(&probe.cancelled), 1);
        assert_eq!(
            count(&probe.started),
            1,
            "the queue was cleared, nothing else sent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r62010_replacing_sink_stops_old_pump() {
        let hub = NotifyHub::new();
        let (old, sink) = stall();
        hub.connect(1, Sink::None);
        hub.set_sink(1, sink);
        hub.notify(1, "rdy://a");
        settle().await;
        let (new, sink) = stall();
        hub.set_sink(1, sink);
        settle().await;
        assert_eq!(count(&old.cancelled), 1, "the old pump stopped");
        hub.notify(1, "rdy://b");
        settle().await;
        assert_eq!(count(&old.started), 1);
        assert_eq!(count(&new.started), 1, "the new pump sends");
    }
}
