//! r6209: an open event stream never outlives a stop or a stalled reader. Each write of the
//! stream is bounded by the daemon's stop and by the one send deadline; the writer here never
//! takes a byte, so the stream ends only through them. No wait is a measure: the writer's own
//! signal says the write is pending, and the join says the stream ended.
use rdy_daemon::site::guard::{ScopeRef, SiteTarget};
use rdy_daemon::site::sse::{self, EpochNow};
use rdy_qa::daemon::Hosted;
use rdy_qa::golden::{land, tiny};
use serde_json::json;
use std::io;
use std::pin::Pin;
use std::sync::mpsc::{Sender, channel};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A connection whose write never completes and whose read never ends: it tells once that a
/// write is pending.
struct Stalled(Option<Sender<()>>);

impl AsyncWrite for Stalled {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncRead for Stalled {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

/// A host with one doc, and an open stream of its page held by a stalled connection that
/// `deadline` bounds. Runs `ends`, which takes the stop sender, once the write is pending (when
/// `wait_pending`; a ready deadline may end the stream before the writer is polled), then
/// joins the stream and checks that its slot and its hold went.
fn stalled_stream<F>(
    deadline: fn() -> F,
    wait_pending: bool,
    ends: impl FnOnce(&tokio::sync::watch::Sender<bool>),
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (dir, mut r) = tiny();
    rdy_qa::golden::write(&mut r, "work", json!([
        {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "alpha", "title": "Alpha", "doc_type": "overview"}},
        {"op": "create", "type": "section", "id": "$s", "parent": "$a", "fields": {"title": "Part"}},
        {"op": "create", "type": "prose", "parent": "$s", "body": "Alpha text."}
    ]))
    .unwrap();
    land(&mut r, "work").unwrap();
    drop(r);
    let h = Hosted::start_in(dir);
    let sh = std::sync::Arc::clone(h.run.as_ref().unwrap().shared());
    let handle = h.run.as_ref().unwrap().handle();
    let target = SiteTarget::Source(ScopeRef::Canon);
    let built = sh.site.refresh(&sh, &target).unwrap();
    let rev = built.live.revs["alpha.html"].clone();
    let sub = sh
        .site
        .subscribe(&sh, &target, "alpha.html", &rev, "a-label")
        .expect("the stream opens");
    assert_eq!(sh.site.streams(), 1);
    let holds = handle.keepers_watch();
    let before = *holds.borrow();
    let hold = handle.hold();
    assert_eq!(*holds.borrow(), before + 1, "the stream's hold counts");
    let (pending_tx, pending) = channel();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let epoch: EpochNow = Box::new(|| Some(0));
    let rt = Hosted::rt();
    let task = rt.spawn(sse::serve_with(
        Stalled(Some(pending_tx)),
        sub,
        hold,
        stop_rx,
        epoch,
        0,
        deadline,
    ));
    if wait_pending {
        pending.recv().expect("the write is pending");
    }
    ends(&stop_tx);
    rt.block_on(task).expect("the stream ends");
    assert_eq!(sh.site.streams(), 0, "the stream's slot went");
    assert_eq!(*holds.borrow(), before, "the stream's hold went");
}

#[test]
fn r6209_sse_stop_releases_a_blocked_writer() {
    stalled_stream(std::future::pending::<()>, true, |stop| {
        stop.send_replace(true);
    });
}

#[test]
fn r6209_sse_deadline_uses_send_timeout() {
    // the deadline future is ready: the injected one stands in for the elapsed send timeout
    stalled_stream(|| std::future::ready(()), false, |_| {});
}
