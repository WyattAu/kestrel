//! Service supervisor (ADR 0004): panic containment + restart with
//! exponential backoff and jitter; `ServiceDegraded` events are never
//! silent. Backoff: 250 ms base, ×2, deterministic jitter (+[0, 10%),
//! loop-retry), cap 5 min; reset after 5 min healthy.

use std::{panic::AssertUnwindSafe, time::Duration};

use kestrel_core::{
    error::KestrelError,
    protocol::{EngineEvent, ServiceId},
};
use loop_retry::{JitterMode, RetryConfig};
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::bus::EventBus;

/// Supervision parameters (ADR 0004 / message-protocol §5).
#[derive(Clone, Copy, Debug)]
pub struct SupervisionConfig {
    /// Base restart delay.
    pub base_backoff: Duration,
    /// Backoff multiplier.
    pub multiplier: f64,
    /// Restart delays get deterministic jitter (loop-retry `Deterministic`
    /// mode, seeded per attempt; reproducible in tests).
    pub jitter: bool,
    /// Maximum delay.
    pub cap: Duration,
    /// Healthy time that resets the backoff.
    pub reset_after: Duration,
}

/// Whole-minute `Duration`s (clippy's preferred unit boundary).
const fn mins(n: u64) -> Duration {
    Duration::from_secs(n * 60)
}

impl Default for SupervisionConfig {
    fn default() -> Self {
        Self {
            base_backoff: Duration::from_millis(250),
            multiplier: 2.0,
            jitter: true,
            cap: mins(5),
            reset_after: mins(5),
        }
    }
}

/// A supervised service: spawns `run` in a task, restarting it (with
/// backoff) whenever it fails or panics, until `stop` fires. `run` receives
/// the per-attempt cancellation token and must return `Ok(())` only on
/// clean shutdown.
pub struct Supervisor;

impl Supervisor {
    /// Computes the restart delay for an attempt under the given config.
    ///
    /// Delay math lives in loop-retry (survey worklist #9): exponential
    /// growth from `base_backoff`, capped at `cap`, then deterministic
    /// jitter — `+[0, 10%)` of the capped delay, clamped to `cap` after
    /// jittering — seeded per attempt, so the sequence is reproducible in
    /// tests and identical across restarts of the same service state.
    #[must_use]
    pub fn backoff(cfg: &SupervisionConfig, attempt: u32, seed: u32) -> Duration {
        RetryConfig {
            max_retries: 0,
            initial_delay: cfg.base_backoff,
            max_delay: cfg.cap,
            backoff_multiplier: cfg.multiplier,
            jitter: false,
            // loop-retry attempts are 0-indexed; supervisor attempts
            // start at 1 (first failure uses the plain base delay).
            jitter_mode: if cfg.jitter {
                JitterMode::Deterministic {
                    seed: u64::from(seed),
                }
            } else {
                JitterMode::None
            },
        }
        .delay_for_attempt(attempt.saturating_sub(1))
    }

    /// Runs the supervision loop for one service.
    ///
    /// The future `factory` is invoked once per (re)start with a fresh
    /// cancellation token; a returned `Err` or a panic triggers backoff +
    /// `ServiceDegraded`. Clean `Ok(())` exits end supervision (service
    /// completed; no restart).
    #[instrument(skip_all, fields(service = %service))]
    pub async fn supervise<F, Fut>(
        service: ServiceId,
        cfg: SupervisionConfig,
        bus: EventBus,
        mut stop: CancellationToken,
        factory: F,
    ) where
        F: Fn(CancellationToken) -> Fut,
        Fut: Future<Output = Result<(), KestrelError>>,
    {
        let mut attempt: u32 = 0;
        loop {
            let attempt_token = stop.child_token();
            let started = tokio::time::Instant::now();
            // Panic containment: catch_unwind around the future; tokio
            // panics surface as JoinError normally, but we run inline in
            // the supervisor task, so AssertUnwindSafe + catch_unwind is
            // the containment boundary (ADR 0004).
            let outcome =
                futures_future_catch(AssertUnwindSafe(factory(attempt_token.clone()))).await;
            match outcome {
                Ok(Ok(())) => {
                    tracing::info!(service = %service, "service stopped cleanly");
                    return;
                }
                Ok(Err(err)) => {
                    if stop.is_cancelled() {
                        return;
                    }
                    Self::degrade(
                        service,
                        cfg,
                        bus.clone(),
                        &mut attempt,
                        started,
                        err,
                        &mut stop,
                    )
                    .await;
                }
                Err(panic_payload) => {
                    if stop.is_cancelled() {
                        return;
                    }
                    let detail = panic_message(&panic_payload);
                    Self::degrade(
                        service,
                        cfg,
                        bus.clone(),
                        &mut attempt,
                        started,
                        KestrelError::Bug { detail },
                        &mut stop,
                    )
                    .await;
                }
            }
        }
    }

    async fn degrade(
        service: ServiceId,
        cfg: SupervisionConfig,
        bus: EventBus,
        attempt: &mut u32,
        started: tokio::time::Instant,
        err: KestrelError,
        stop: &mut CancellationToken,
    ) {
        // Reset backoff after a healthy stretch (ADR 0004).
        if started.elapsed() >= cfg.reset_after {
            *attempt = 0;
        }
        *attempt += 1;
        let restart_in = Self::backoff(&cfg, *attempt, 1_000_u32.wrapping_add(*attempt));
        tracing::warn!(
            service = %service,
            error = %err,
            attempt = *attempt,
            restart_in_ms = u64::try_from(restart_in.as_millis()).unwrap_or(u64::MAX),
            "service degraded; restarting"
        );
        bus.publish(EngineEvent::ServiceDegraded {
            service,
            error: err,
            restart_in,
        });
        tokio::select! {
            () = stop.cancelled() => {}
            () = tokio::time::sleep(restart_in) => {}
        }
    }
}

async fn futures_future_catch<F: Future>(
    fut: std::panic::AssertUnwindSafe<F>,
) -> Result<F::Output, Box<dyn std::any::Any + Send>> {
    futures::FutureExt::catch_unwind(fut).await
}

/// Spawns a supervised service task (ADR 0004): `factory` is invoked once
/// per (re)start with a fresh attempt token; a panic or `Err` emits
/// `ServiceDegraded` on the bus and restarts with exponential backoff.
///
/// `stop` is the engine-level cancellation token: when it fires, the
/// current attempt's child token cancels and supervision ends. A clean
/// `Ok(())` from the factory (i.e. the service stopping on cancellation)
/// also ends supervision.
//
// The returned handle lets callers observe the end of supervision (tests,
// teardown); production call sites intentionally detach the task.
pub fn spawn_supervised<F, Fut>(
    service: ServiceId,
    bus: EventBus,
    stop: tokio_util::sync::CancellationToken,
    factory: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), KestrelError>> + Send + 'static,
{
    tokio::spawn(Supervisor::supervise(
        service,
        SupervisionConfig::default(),
        bus,
        stop,
        factory,
    ))
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "opaque panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        let cfg = SupervisionConfig::default();
        let first = Supervisor::backoff(&cfg, 1, 1);
        assert!(first.as_millis() >= 200 && first.as_millis() <= 300);
        let a5 = Supervisor::backoff(&cfg, 5, 1);
        let a12 = Supervisor::backoff(&cfg, 12, 1);
        assert!(a5 > first);
        assert!(a12 >= a5);
        assert!(a12 <= cfg.cap);
    }

    #[tokio::test]
    async fn failing_service_is_restarted_with_events() {
        let bus = EventBus::new();
        let mut events = bus.subscribe();
        let counter = Arc::new(AtomicU32::new(0));
        let c = counter.clone();
        let stop = CancellationToken::new();
        let cfg = SupervisionConfig {
            base_backoff: Duration::from_millis(5),
            multiplier: 1.0,
            jitter: false,
            cap: Duration::from_millis(5),
            reset_after: Duration::from_mins(5),
        };
        let task = tokio::spawn(Supervisor::supervise(
            ServiceId::Index,
            cfg,
            bus.clone(),
            stop.clone(),
            move |token| {
                let c = c.clone();
                async move {
                    if c.fetch_add(1, Ordering::SeqCst) >= 2 {
                        // Third start: wait for cancellation then exit clean.
                        token.cancelled().await;
                        Ok(())
                    } else {
                        Err(KestrelError::IndexCommitFailed)
                    }
                }
            },
        ));
        // Two quick failures before the third run settles.
        let mut degraded = 0;
        while degraded < 2 {
            if let Ok(EngineEvent::ServiceDegraded { service, .. }) = events.recv().await
                && service == ServiceId::Index
            {
                degraded += 1;
            }
        }
        stop.cancel();
        task.await.unwrap();
        assert!(
            counter.load(Ordering::SeqCst) >= 3,
            "restarted to third run"
        );
    }

    #[tokio::test]
    async fn spawn_supervised_reports_service_id_and_restarts_after_panic() {
        let bus = EventBus::new();
        let mut events = bus.subscribe();
        let counter = Arc::new(AtomicU32::new(0));
        let c = counter.clone();
        let stop = CancellationToken::new();
        let handle = spawn_supervised(
            ServiceId::Snooze,
            bus.clone(),
            stop.clone(),
            move |attempt| {
                let c = c.clone();
                async move {
                    // First run panics; the supervisor must contain it and
                    // restart.
                    assert!(c.fetch_add(1, Ordering::SeqCst) != 0, "service exploded");
                    // Second run: live until cancelled.
                    attempt.cancelled().await;
                    Ok(())
                }
            },
        );
        // First run panics -> ServiceDegraded with the right service id.
        match events.recv().await {
            Ok(EngineEvent::ServiceDegraded { service, error, .. }) => {
                assert_eq!(service, ServiceId::Snooze);
                assert_eq!(error.kind(), "engine.bug");
            }
            other => panic!("expected ServiceDegraded, got {other:?}"),
        }
        stop.cancel();
        handle.await.unwrap();
        assert!(
            counter.load(Ordering::SeqCst) >= 2,
            "service must have been restarted after the panic"
        );
    }

    #[tokio::test]
    async fn panicking_service_is_contained() {
        let bus = EventBus::new();
        let mut events = bus.subscribe();
        let counter = Arc::new(AtomicU32::new(0));
        let c = counter.clone();
        let stop = CancellationToken::new();
        let cfg = SupervisionConfig {
            base_backoff: Duration::from_millis(5),
            multiplier: 1.0,
            jitter: false,
            cap: Duration::from_millis(5),
            reset_after: Duration::from_mins(5),
        };
        let task = tokio::spawn(Supervisor::supervise(
            ServiceId::Search,
            cfg,
            bus.clone(),
            stop.clone(),
            move |token| {
                let c = c.clone();
                async move {
                    assert!(c.fetch_add(1, Ordering::SeqCst) != 0, "service exploded");
                    token.cancelled().await;
                    Ok(())
                }
            },
        ));
        match events.recv().await {
            Ok(EngineEvent::ServiceDegraded { error, .. }) => {
                assert_eq!(error.kind(), "engine.bug");
            }
            other => panic!("expected ServiceDegraded, got {other:?}"),
        }
        stop.cancel();
        task.await.unwrap();
    }
}
