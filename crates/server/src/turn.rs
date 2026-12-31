//! A request's turn: a slot among [`MAX_IN_FLIGHT`], the time limit, and
//! which of that limit and the request's write comes first.
//!
//! Store work and calculations run on blocking threads, where nothing can
//! stop them.  So a request that runs out of time is answered 408 while its
//! handler goes on, and it keeps its slot until that ends: requests nobody
//! waits for any more still count.  A handler about to write asks its
//! [`Turn`] first, so a 408 always means that nothing was written.

use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use tokio::sync::{MutexGuard, Semaphore};
use tokio::time::Instant;

use crate::{ApiError, AppState};

/// Requests in flight across all routes; the rest wait for a slot.
pub const MAX_IN_FLIGHT: usize = 64;
/// What a request answered 408 is told.
pub const TIMED_OUT: &str = "request timed out";

/// The slots, for [`AppState`].
pub fn slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_IN_FLIGHT))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum First {
    Write,
    TimeLimit,
}

/// Which came first for a request, once either has.  A request extension,
/// shared by [`limit`] and the handler.
#[derive(Clone, Default)]
pub struct Turn(Arc<OnceLock<First>>);

impl Turn {
    /// Whether the request may write now.  From then on it is not answered
    /// 408: its client waits to hear what became of the write.
    pub fn may_write(&self) -> bool {
        *self.0.get_or_init(|| First::Write) == First::Write
    }

    /// Whether the client has been told 408, so that its answer is not
    /// worth working out.
    pub fn timed_out(&self) -> bool {
        self.0.get() == Some(&First::TimeLimit)
    }

    /// Whether the time limit comes before any write.
    fn time_out(&self) -> bool {
        *self.0.get_or_init(|| First::TimeLimit) == First::TimeLimit
    }

    /// The lock every writer takes, for a write that may go ahead.
    pub async fn write<'a>(&self, state: &'a AppState) -> Result<MutexGuard<'a, ()>, ApiError> {
        let lock = state.write_lock.lock().await;
        match self.may_write() {
            true => Ok(lock),
            false => Err(ApiError::Rejected(
                StatusCode::REQUEST_TIMEOUT,
                TIMED_OUT.into(),
            )),
        }
    }
}

/// Hold a request to its slot and its time, the wait for the slot included.
pub async fn limit(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let late = || (StatusCode::REQUEST_TIMEOUT, TIMED_OUT).into_response();
    let deadline = Instant::now() + state.request_timeout;
    let slot = state.in_flight.clone().acquire_owned();
    let Ok(Ok(slot)) = tokio::time::timeout_at(deadline, slot).await else {
        return late();
    };
    let turn = Turn::default();
    // The handler outlives a 408, so a body still arriving ends at the
    // deadline: a client that sends one slowly must not keep the slot.
    let late_body = turn.clone();
    let mut req = req.map(|body| {
        let until = async move {
            tokio::time::sleep_until(deadline).await;
            late_body.time_out();
        };
        Body::from_stream(body.into_data_stream().take_until(Box::pin(until)))
    });
    req.extensions_mut().insert(turn.clone());
    let mut work = tokio::spawn(async move {
        let _slot = slot;
        next.run(req).await
    });
    let done = match tokio::time::timeout_at(deadline, &mut work).await {
        Ok(_) if turn.timed_out() => return late(),
        Ok(done) => done,
        Err(_) if turn.time_out() => return late(),
        Err(_) => work.await,
    };
    done.unwrap_or_else(|e| ApiError::Internal(format!("request: {e}")).into_response())
}
