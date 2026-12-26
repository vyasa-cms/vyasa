//! The circuit breaker at Sarathi's model seam: every call a run sends is
//! recorded on its model's breaker, by the rule [`crate::failover`] uses
//! for Vyasa's loop, so both harnesses open and close the same breaker.

use std::ops::Range;

use sarathi_core::driver::{BoxFuture, CallFailure, ModelCaller, Received};
use sarathi_core::ToolDef;
use sarathi_log::RequestParts;
use sarathi_protocol::{CallId, ErrorKind, RawJson};

use crate::CircuitBreaker;

/// A [`ModelCaller`] that records what each send says about the model.
pub(super) struct Recorded<C> {
    inner: C,
    breaker: Option<CircuitBreaker>,
}

impl<C> Recorded<C> {
    pub(super) fn new(inner: C, breaker: Option<CircuitBreaker>) -> Self {
        Self { inner, breaker }
    }
}

/// Whether a failed call counts against the model: the provider or the way
/// to it failed. A 4xx is about this request or this key, and the kinds
/// without a status that never reached the provider say nothing about it.
fn is_infrastructure(failure: &CallFailure) -> bool {
    match failure.status {
        Some(400..=499) => false,
        Some(500..=599) => true,
        _ => matches!(
            failure.kind,
            ErrorKind::Upstream
                | ErrorKind::Network
                | ErrorKind::Timeout
                | ErrorKind::Malformed
                | ErrorKind::Unassemblable
        ),
    }
}

impl<C: ModelCaller> ModelCaller for Recorded<C> {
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

    fn prepare(&self, parts: &RequestParts<'_>) -> Result<(Vec<u8>, Self::Prepared), CallFailure> {
        self.inner.prepare(parts)
    }

    fn send(&self, request: Self::Prepared) -> BoxFuture<'_, Result<Received, CallFailure>> {
        let sent = self.inner.send(request);
        Box::pin(async move {
            let answer = sent.await;
            if let Some(breaker) = &self.breaker {
                match &answer {
                    Ok(_) => breaker.record_success(),
                    Err(failure) if is_infrastructure(failure) => breaker.record_failure(),
                    Err(_) => {}
                }
            }
            answer
        })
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sarathi_protocol::ResponseView;

    use super::*;

    /// A caller whose answer is the prepared status: a failure, or success.
    struct Canned;

    impl ModelCaller for Canned {
        type Prepared = Option<u16>;

        fn protocol(&self) -> &'static str {
            "canned"
        }

        fn params(&self) -> RawJson {
            RawJson::string("")
        }

        fn render_tools(&self, _: &[ToolDef]) -> Result<Option<RawJson>, CallFailure> {
            Ok(None)
        }

        fn result_block(&self, _: &CallId, content: &RawJson, _: bool) -> RawJson {
            content.clone()
        }

        fn prepare(&self, _: &RequestParts<'_>) -> Result<(Vec<u8>, Option<u16>), CallFailure> {
            Ok((Vec::new(), None))
        }

        fn send(&self, status: Option<u16>) -> BoxFuture<'_, Result<Received, CallFailure>> {
            Box::pin(async move {
                match status {
                    Some(status) => Err(failure(ErrorKind::Upstream, Some(status))),
                    None => self.read(&RawJson::string(""), 0..0),
                }
            })
        }

        fn read(&self, body: &RawJson, content: Range<u32>) -> Result<Received, CallFailure> {
            Ok(Received::new(
                body.clone(),
                content,
                ResponseView::default(),
            ))
        }
    }

    #[tokio::test]
    async fn sends_open_and_close_the_breaker() {
        let breaker = CircuitBreaker::new(3, Duration::from_secs(60));
        let caller = Recorded::new(Canned, Some(breaker.clone()));
        for _ in 0..3 {
            assert!(breaker.allows());
            assert!(caller.send(Some(500)).await.is_err());
        }
        assert!(!breaker.allows());
        assert!(caller.send(None).await.is_ok());
        assert!(breaker.allows());
    }

    fn failure(kind: ErrorKind, status: Option<u16>) -> CallFailure {
        let mut failure = CallFailure::new(kind, "x");
        failure.status = status;
        failure
    }

    #[test]
    fn only_infrastructure_failures_count() {
        for (kind, status) in [
            (ErrorKind::Upstream, Some(500)),
            (ErrorKind::Upstream, Some(529)),
            (ErrorKind::Upstream, None),
            (ErrorKind::Network, None),
            (ErrorKind::Timeout, None),
            (ErrorKind::Malformed, Some(200)),
        ] {
            assert!(is_infrastructure(&failure(kind, status)), "{kind:?}");
        }
        for (kind, status) in [
            (ErrorKind::Auth, Some(401)),
            (ErrorKind::InvalidRequest, Some(400)),
            (ErrorKind::RateLimited, Some(429)),
            (ErrorKind::InvalidRequest, None),
            (ErrorKind::Cancelled, None),
            (ErrorKind::BudgetExceeded, None),
        ] {
            assert!(!is_infrastructure(&failure(kind, status)), "{kind:?}");
        }
    }
}
