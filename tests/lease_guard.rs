use ap_runner::controller_guard::{GuardState, LeaseUpdate, supervise};
use std::{cell::Cell, time::Duration};
use tokio::time::sleep;

#[tokio::test]
async fn renewal_advances_revision_while_work_runs() {
    let seen = Cell::new(0u64);
    let result = supervise(
        async {
            sleep(Duration::from_millis(65)).await;
            42
        },
        1,
        Duration::from_millis(90),
        Duration::from_millis(15),
        |revision| {
            assert_eq!(revision, 1 + seen.get());
            seen.set(seen.get() + 1);
            async move {
                LeaseUpdate::Continue {
                    revision: revision + 1,
                    remaining: Duration::from_millis(90),
                }
            }
        },
    )
    .await;
    assert_eq!(result, GuardState::Finished(42));
    assert!(seen.get() >= 1);
}

#[tokio::test]
async fn explicit_stop_and_stale_revision_discard_work() {
    for invalid in [false, true] {
        let outcome = supervise(
            async {
                sleep(Duration::from_millis(150)).await;
                42
            },
            1,
            Duration::from_millis(80),
            Duration::from_millis(10),
            move |revision| async move {
                if invalid {
                    LeaseUpdate::Continue {
                        revision,
                        remaining: Duration::from_secs(1),
                    }
                } else {
                    LeaseUpdate::Stop
                }
            },
        )
        .await;
        assert_eq!(
            outcome,
            if invalid {
                GuardState::Uncertain
            } else {
                GuardState::Stopped
            }
        );
    }
}

#[tokio::test]
async fn hanging_renewal_cannot_retain_work_after_original_deadline() {
    let outcome = supervise(
        async {
            sleep(Duration::from_millis(140)).await;
            42
        },
        1,
        Duration::from_millis(45),
        Duration::from_millis(10),
        |_| async {
            sleep(Duration::from_millis(140)).await;
            LeaseUpdate::Stop
        },
    )
    .await;
    assert_eq!(outcome, GuardState::LeaseExpired);
}

#[tokio::test]
async fn controlled_loop_finishes_inflight_work_and_stops_polling() {
    use ap_runner::controller_guard::bounded_work_loop;
    let calls = Cell::new(0);
    let outcome = bounded_work_loop(
        async { sleep(Duration::from_millis(10)).await },
        4,
        3,
        Duration::from_millis(5),
        || {
            calls.set(calls.get() + 1);
            async {
                sleep(Duration::from_millis(50)).await;
                Ok::<_, ()>(true)
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (outcome.completed, outcome.drained, calls.get()),
        (1, true, 1)
    );
}

#[tokio::test]
async fn controlled_loop_caps_consecutive_idle_polls() {
    use ap_runner::controller_guard::bounded_work_loop;
    let calls = Cell::new(0);
    let outcome = bounded_work_loop(
        std::future::pending(),
        4,
        2,
        Duration::from_millis(1),
        || {
            calls.set(calls.get() + 1);
            async { Ok::<_, ()>(false) }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (outcome.completed, outcome.drained, calls.get()),
        (0, false, 2)
    );
}

#[tokio::test]
async fn shutdown_already_pending_does_not_admit_a_job() {
    use ap_runner::controller_guard::bounded_work_loop;
    let calls = Cell::new(0);
    let outcome = bounded_work_loop(async {}, 1, 1, Duration::from_millis(1), || {
        calls.set(calls.get() + 1);
        async { Ok::<_, ()>(true) }
    })
    .await
    .unwrap();
    assert_eq!(
        (outcome.completed, outcome.drained, calls.get()),
        (0, true, 0)
    );
}

#[tokio::test]
async fn attempt_deadline_cancels_work_even_during_a_stalled_lease_renewal() {
    use ap_runner::controller_guard::attempt;
    use std::{rc::Rc, cell::Cell};
    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag { fn drop(&mut self) { self.0.set(true); } }
    let dropped = Rc::new(Cell::new(false));
    let flag = DropFlag(dropped.clone());
    let work = async move { let _flag = flag; std::future::pending::<()>().await };
    let result = attempt(Duration::from_millis(30), supervise(
        work, 1, Duration::from_secs(10), Duration::from_millis(5),
        |_| std::future::pending::<LeaseUpdate>()
    )).await;
    assert_eq!(result, GuardState::TimedOut);
    assert!(dropped.get());
}

#[tokio::test]
async fn continuous_service_survives_empty_polls_then_drains() {
    use ap_runner::controller_guard::bounded_work_loop;
    let calls = Cell::new(0u32);
    let result = bounded_work_loop(async { sleep(Duration::from_millis(35)).await },
        0, 0, Duration::from_millis(1), || {
            let call = calls.get() + 1;
            calls.set(call);
            async move { Ok::<_, ()>(call == 3) }
        }).await.unwrap();
    assert!(calls.get() > 3);
    assert_eq!(result.completed, 1);
    assert!(result.drained);
}

#[tokio::test]
async fn cancellation_is_distinct_from_fencing_and_drops_unfinished_work() {
    let result = supervise(std::future::pending::<()>(), 1, Duration::from_secs(1), Duration::from_millis(5),
        |_| async { LeaseUpdate::Cancel }).await;
    assert_eq!(result, GuardState::Cancelled);
}
