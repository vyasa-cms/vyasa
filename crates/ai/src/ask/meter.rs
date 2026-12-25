//! Counts a run's model calls and stops it: no call is sent after the run
//! has its result or has used its calls.

use std::future::{pending, poll_fn, Future};
use std::ops::Range;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::task::Poll;

use sarathi_core::driver::{BoxFuture, CallFailure, ModelCaller, Received};
use sarathi_core::ToolDef;
use sarathi_log::RequestParts;
use sarathi_protocol::{CallId, RawJson};

use crate::harness::sarathi::WrapCaller;
use crate::usage::{AiUsageSink, Billed};

/// What a whole run sent and was billed for.
#[derive(Clone, Default)]
pub(super) struct Tally(Arc<Counts>);

#[derive(Default)]
struct Counts {
    sent: AtomicU32,
    billed: AtomicU32,
}

impl Tally {
    pub(super) fn sent(&self) -> u32 {
        self.0.sent.load(Ordering::SeqCst)
    }

    pub(super) fn billed(&self) -> u32 {
        self.0.billed.load(Ordering::SeqCst)
    }
}

/// One model's calls.
#[derive(Clone)]
pub(super) struct Meter(Arc<Gauge>);

struct Gauge {
    left: AtomicU32,
    settled: AtomicBool,
    stopped: AtomicBool,
    tally: Tally,
}

impl Meter {
    pub(super) fn new(calls: u32, tally: &Tally) -> Self {
        Self(Arc::new(Gauge {
            left: AtomicU32::new(calls),
            settled: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            tally: tally.clone(),
        }))
    }

    /// The run has its result: the next call is not sent.
    pub(super) fn settle(&self) {
        self.0.settled.store(true, Ordering::SeqCst);
    }

    /// Whether a call may be sent; counts it when it may.
    fn admit(&self) -> bool {
        let gauge = &self.0;
        let free = !gauge.settled.load(Ordering::SeqCst)
            && gauge
                .left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
        if free {
            gauge.tally.0.sent.fetch_add(1, Ordering::SeqCst);
        } else {
            gauge.stopped.store(true, Ordering::SeqCst);
        }
        free
    }

    /// `run`'s output, or `None` when it asked for a call it does not get.
    ///
    /// That call never resolves, so the run stays where it is and is dropped
    /// here. The flag is set while `run` is polled, so no wake-up is missed.
    pub(super) async fn until_stopped<F: Future>(&self, run: F) -> Option<F::Output> {
        let mut run = pin!(run);
        poll_fn(|cx| match run.as_mut().poll(cx) {
            Poll::Ready(out) => Poll::Ready(Some(out)),
            Poll::Pending if self.0.stopped.load(Ordering::SeqCst) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        })
        .await
    }
}

impl WrapCaller for Meter {
    type Caller<C: ModelCaller> = Metered<C>;

    fn wrap<C: ModelCaller>(self, caller: C) -> Metered<C> {
        Metered {
            inner: caller,
            meter: self,
        }
    }

    /// A provider may charge for an attempt that failed, and only calls are
    /// counted, so each call is one attempt.
    fn retries(&self) -> bool {
        false
    }
}

/// A model caller behind a [`Meter`].
pub(super) struct Metered<C> {
    inner: C,
    meter: Meter,
}

impl<C: ModelCaller> ModelCaller for Metered<C> {
    type Prepared = C::Prepared;

    fn protocol(&self) -> &str {
        self.inner.protocol()
    }

    fn params(&self) -> RawJson {
        self.inner.params()
    }

    fn render_tools(&self, tools: &[ToolDef]) -> Result<Option<RawJson>, CallFailure> {
        self.inner.render_tools(tools)
    }

    fn result_block(&self, call: &CallId, content: &RawJson, is_error: bool) -> RawJson {
        self.inner.result_block(call, content, is_error)
    }

    fn prepare(&self, parts: &RequestParts<'_>) -> Result<(Vec<u8>, C::Prepared), CallFailure> {
        self.inner.prepare(parts)
    }

    fn send(&self, request: C::Prepared) -> BoxFuture<'_, Result<Received, CallFailure>> {
        if self.meter.admit() {
            self.inner.send(request)
        } else {
            Box::pin(pending())
        }
    }

    fn read(&self, body: &RawJson, content: Range<u32>) -> Result<Received, CallFailure> {
        self.inner.read(body, content)
    }

    fn count_tokens(
        &self,
        parts: &RequestParts<'_>,
    ) -> Option<BoxFuture<'_, Result<u64, CallFailure>>> {
        self.inner.count_tokens(parts)
    }
}

/// The caller's sink without a failure's text: a provider's error can quote
/// the question back.
pub(super) struct Quiet<'s> {
    sink: &'s dyn AiUsageSink,
    tally: Tally,
}

impl<'s> Quiet<'s> {
    pub(super) fn new(sink: &'s dyn AiUsageSink, tally: &Tally) -> Self {
        Self {
            sink,
            tally: tally.clone(),
        }
    }
}

impl AiUsageSink for Quiet<'_> {
    fn log_success(&self, provider: &str, model: &str, purpose: &str, pt: u32, ct: u32) {
        self.sink.log_success(provider, model, purpose, pt, ct);
    }

    fn log_failure(&self, provider: &str, model: &str, purpose: &str, _error: &str) {
        self.sink
            .log_failure(provider, model, purpose, "the model call failed");
    }

    fn log_cache(&self, provider: &str, model: &str, purpose: &str, written: u32, read: u32) {
        self.sink.log_cache(provider, model, purpose, written, read);
    }

    fn log_billed(&self, provider: &str, model: &str, purpose: &str, billed: Billed, usable: bool) {
        // A provider that leaves `usage` out of its answer is read as zeros.
        // Every call reads and writes something, so that is no report: the
        // call stays among those the caller has to estimate.
        if billed.prompt == 0 || billed.completion == 0 {
            return;
        }
        self.tally.0.billed.fetch_add(1, Ordering::SeqCst);
        self.sink
            .log_billed(provider, model, purpose, billed, usable);
    }

    fn log_spend(&self, provider: &str, model: &str, purpose: &str, pt: u32, ct: u32) {
        self.sink.log_spend(provider, model, purpose, pt, ct);
    }
}
