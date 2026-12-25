//! Monotonic supervision of a single leased execution.
use std::{future::Future, time::Duration};
use tokio::time::{Instant, sleep_until, timeout_at};

#[derive(Debug, PartialEq, Eq)]
pub enum GuardState<T> {
    Finished(T),
    Stopped,
    Cancelled,
    TimedOut,
    LeaseExpired,
    Uncertain,
}

/// One absolute deadline for setup, provider execution and lease supervision.
/// The timeout encloses renewal as well as work so a hung controller request
/// cannot extend the attempt budget. Dropping work releases its owned resources.
pub async fn attempt<T>(budget: Duration, work: impl Future<Output = GuardState<T>>) -> GuardState<T> {
    tokio::time::timeout(budget, work).await.unwrap_or(GuardState::TimedOut)
}

pub enum LeaseUpdate {
    Continue { revision: u64, remaining: Duration },
    Stop,
    Cancel,
    Unavailable,
}

/// Drop the execution on cancellation, stale control or lost lease. The caller
/// must configure child execution to stop on drop and never replay it blindly.
pub async fn supervise<W, R, T>(
    work: W,
    mut revision: u64,
    remaining: Duration,
    interval: Duration,
    mut renew: impl FnMut(u64) -> R,
) -> GuardState<T>
where
    W: Future<Output = T>,
    R: Future<Output = LeaseUpdate>,
{
    if remaining.is_zero() { return GuardState::LeaseExpired; }
    if interval.is_zero() { return GuardState::Uncertain; }
    tokio::pin!(work);
    let Some(mut deadline) = Instant::now().checked_add(remaining) else {
        return GuardState::Uncertain;
    };
    loop {
        let now = Instant::now();
        let left = deadline.saturating_duration_since(now);
        if left.is_zero() {
            return GuardState::LeaseExpired;
        }
        let next = now + interval.min(left / 2);
        tokio::select! {
            biased;
            _ = sleep_until(next) => {},
            result = &mut work => {
                return if Instant::now() < deadline {
                    GuardState::Finished(result)
                } else { GuardState::LeaseExpired };
            }
        }
        match timeout_at(deadline, renew(revision)).await {
            Ok(LeaseUpdate::Stop) => return GuardState::Stopped,
            Ok(LeaseUpdate::Cancel) => return GuardState::Cancelled,
            Err(_) => return GuardState::LeaseExpired,
            Ok(LeaseUpdate::Continue {
                revision: accepted,
                remaining,
            }) if revision.checked_add(1) == Some(accepted) && !remaining.is_zero() => {
                let Some(updated) = Instant::now().checked_add(remaining) else {
                    return GuardState::Uncertain;
                };
                revision = accepted;
                deadline = updated;
            }
            _ => return GuardState::Uncertain,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct LoopSummary {
    pub completed: u64,
    pub drained: bool,
}

/// Run bounded admissions without abandoning the in-flight future on a drain
/// signal. The admitted job's own lease and deadline continue to apply.
pub async fn bounded_work_loop<S, W, E>(
    shutdown: S,
    max_jobs: u16,
    idle_limit: u16,
    interval: Duration,
    mut poll_one: impl FnMut() -> W,
) -> Result<LoopSummary, E>
where
    S: Future<Output = ()>,
    W: Future<Output = Result<bool, E>>,
{
    tokio::pin!(shutdown);
    // Zero caps are used only for the explicit continuous-service option.
    let mut completed = 0u64;
    let mut idle = 0u16;
    let within_bounds = |completed, idle| (max_jobs == 0 || completed < u64::from(max_jobs))
        && (idle_limit == 0 || idle < idle_limit);
    while within_bounds(completed, idle) {
        let work = async { poll_one().await };
        tokio::pin!(work);
        let begun = std::sync::atomic::AtomicBool::new(false);
        let tracked = std::future::poll_fn(|cx| {
            begun.store(true, std::sync::atomic::Ordering::Relaxed);
            work.as_mut().poll(cx)
        });
        tokio::pin!(tracked);
        let claimed = tokio::select! {
            biased;
            _ = &mut shutdown => {
                if begun.load(std::sync::atomic::Ordering::Relaxed) && (&mut tracked).await? { completed = completed.saturating_add(1); }
                return Ok(LoopSummary { completed, drained: true });
            }
            claimed = &mut tracked => claimed?,
        };
        if claimed {
            completed = completed.saturating_add(1);
            idle = 0;
        } else {
            idle = idle.saturating_add(1);
        }
        if !within_bounds(completed, idle) {
            break;
        }
        tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(LoopSummary { completed, drained: true }),
            _ = tokio::time::sleep(interval) => {},
        }
    }
    Ok(LoopSummary {
        completed,
        drained: false,
    })
}
