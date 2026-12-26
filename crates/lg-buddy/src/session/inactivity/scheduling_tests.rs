use super::{InactivityDecision::*, InactivityEngine, InactivityObservation::*};
use crate::session::activity::ActivityEvaluation;
use std::time::{Duration, Instant};

const SECOND: Duration = Duration::from_secs(1);

fn reading(latest_activity: Option<Instant>, needs_pull: bool) -> ActivityEvaluation {
    ActivityEvaluation {
        latest_activity,
        needs_pull,
        native_available: true,
    }
}

fn due(engine: &InactivityEngine, from: Instant) -> Option<Instant> {
    engine.time_until_action(from).map(|delay| from + delay)
}

fn query(engine: &mut InactivityEngine, at: Instant) {
    assert!(!engine.activity_requests().query_pending);
    assert_eq!(
        engine.observe_deadline(at, || panic!("query directly"), || panic!("early gate")),
        NoOp
    );
    assert!(engine.activity_requests().query_pending);
    assert_eq!(due(engine, at), None, "wait for the reply");
}

#[test]
fn push_waits_for_expiry_and_ongoing_activity_can_then_refine_to_an_earlier_time() {
    let start = Instant::now();
    let mut engine = InactivityEngine::new(300 * SECOND, start);
    assert_eq!(engine.activity_requests().idle_interval, 300 * SECOND);
    engine.observe_evaluation(&reading(Some(start), false));
    assert_eq!(due(&engine, start), Some(start + 300 * SECOND));
    assert_eq!(
        engine.observe_deadline(start + 150 * SECOND, || panic!("no poll"), || panic!()),
        NoOp
    );
    let expiry = start + 300 * SECOND;
    assert_eq!(
        engine.observe_deadline(expiry, || reading(Some(expiry), false), || panic!()),
        NoOp
    );
    assert_eq!(due(&engine, expiry), Some(expiry + 300 * SECOND));
    // The idle notification dates the last input to 10 s, not the last evaluation.
    let idle = reading(Some(start + 10 * SECOND), false);
    engine.observe_evaluation(&idle);
    assert_eq!(due(&engine, expiry), Some(expiry + 10 * SECOND));
    assert_eq!(
        engine.observe_deadline(expiry + 10 * SECOND, || idle, || true),
        BlankNow
    );
}

#[test]
fn startup_is_only_a_fallback_when_a_measurement_predates_the_monitor() {
    let start = Instant::now() + 60 * SECOND;
    let mut engine = InactivityEngine::new(300 * SECOND, start);
    engine.observe_evaluation(&reading(None, true));
    let sample = start + 150 * SECOND;
    assert_eq!(due(&engine, start), Some(sample));
    query(&mut engine, sample);

    // The first reply reports 210 s idle, placing the last input 60 s before startup.
    let last_input = sample - 210 * SECOND;
    engine.observe_evaluation(&reading(Some(last_input), true));
    engine.complete_activity_query(sample, |_| reading(Some(last_input), true));
    assert_eq!(due(&engine, sample), Some(start + 195 * SECOND));

    let expiry = start + 240 * SECOND;
    let mut now = sample;
    loop {
        let next = due(&engine, now).unwrap();
        assert!(next > now && next <= expiry);
        if next == expiry {
            break;
        }
        query(&mut engine, next);
        engine.complete_activity_query(next, |_| reading(Some(last_input), true));
        now = next;
    }
    assert_eq!(
        engine.observe_deadline(expiry, || reading(Some(last_input), true), || true),
        BlankNow
    );
}

#[test]
fn ignored_inhibition_uses_the_remaining_time_and_new_input_reschedules_it() {
    let start = Instant::now();
    let mut engine = InactivityEngine::new(300 * SECOND, start);
    engine.observe_evaluation(&reading(Some(start), true));
    engine.observe_inhibition(false);
    let sample = start + 150 * SECOND;
    assert_eq!(due(&engine, start), Some(sample));
    query(&mut engine, sample);
    // A changed reading arrives on the observation channel before completion.
    let measured = Some(start + 50 * SECOND);
    engine.observe_evaluation(&reading(measured, true));
    assert_eq!(engine.observe_time(sample, || panic!()), NoOp);
    engine.complete_activity_query(sample, |_| reading(measured, true));
    assert_eq!(due(&engine, sample), Some(start + 250 * SECOND));
    engine.observe_evaluation(&reading(measured, false));
    assert_eq!(due(&engine, sample), Some(start + 350 * SECOND));
    engine.observe_evaluation(&reading(measured, true));
    query(&mut engine, start + 250 * SECOND);
    let input = start + 251 * SECOND;
    engine.observe_activity(UserActivityObserved, input);
    engine.observe_evaluation(&reading(measured, true));
    engine.complete_activity_query(input, |_| reading(measured, true));
    assert_eq!(due(&engine, input), Some(input + 150 * SECOND));
    engine.observe_evaluation(&reading(None, false));
    assert_eq!(due(&engine, input), Some(input + 300 * SECOND));
}

#[test]
fn inhibition_and_mode_changes_stop_and_resume_queries_without_moving_activity() {
    let start = Instant::now();
    let mut engine = InactivityEngine::new(30 * SECOND, start);
    engine.observe_evaluation(&reading(None, true));
    engine.observe_inhibition(true);
    assert_eq!(due(&engine, start), Some(start + 30 * SECOND));
    assert_eq!(engine.observe_time(start + 15 * SECOND, || panic!()), NoOp);
    assert!(!engine.activity_requests().query_pending);
    // Loss of the blocking contribution leaves the source in pull mode.
    engine.observe_inhibition(false);
    let now = start + 18 * SECOND;
    query(&mut engine, now);
    engine.observe_inhibition(true);
    assert!(!engine.activity_requests().query_pending);
    engine.complete_activity_query(now + SECOND, |_| panic!("inhibition cancelled the query"));
    let resumed = now + SECOND;
    assert_eq!(due(&engine, resumed), Some(start + 30 * SECOND));
    engine.observe_inhibition(false);
    let next = due(&engine, resumed).unwrap();
    assert!(next >= now + SECOND && next < start + 30 * SECOND);
    query(&mut engine, next);
    engine.observe_evaluation(&reading(None, false));
    assert!(!engine.activity_requests().query_pending);
    assert_eq!(due(&engine, next), Some(start + 30 * SECOND));
}

#[test]
fn unchanged_and_failed_queries_advance_from_completion_and_respect_both_caps() {
    // The first reply arrives late. Subsequent requests complete immediately.
    // The 1 s cap lands exactly at expiry in the first case. In the second,
    // the 200 ms cap leaves 25 ms until expiry.
    for (seconds, reply_ms, queries_ms) in [
        (20, 12_000, [16_000, 18_000, 19_000]),
        (2, 1_100, [1_550, 1_775, 1_975]),
    ] {
        let start = Instant::now();
        let timeout = seconds * SECOND;
        let mut engine = InactivityEngine::new(timeout, start);
        engine.observe_evaluation(&reading(Some(start), true));
        query(&mut engine, start + timeout / 2);
        // Unchanged and failed requests complete without publishing new readings.
        let mut now = start + Duration::from_millis(reply_ms);
        engine.complete_activity_query(now, |at| {
            assert_eq!(at, now, "evaluate at reply time");
            reading(Some(start), true)
        });
        for ms in queries_ms {
            let at = start + Duration::from_millis(ms);
            assert_eq!(due(&engine, now), Some(at));
            query(&mut engine, at);
            engine.complete_activity_query(at, |_| reading(Some(start), true));
            now = at;
        }
        let expiry = start + timeout;
        assert_eq!(due(&engine, now), Some(expiry));
        assert_eq!(
            engine.observe_deadline(expiry, || reading(Some(start), true), || false),
            NoOp
        );
        assert_eq!(engine.observe_time(expiry, || true), BlankNow);
        assert_eq!(engine.activity_requests().watch_input_from, Some(expiry));
    }
}

#[test]
fn invalidation_after_failed_measurements_exposes_the_independent_input_deadline() {
    let start = Instant::now();
    let mut engine = InactivityEngine::new(20 * SECOND, start);
    engine.observe_activity(UserActivityObserved, start + 5 * SECOND);
    engine.observe_evaluation(&reading(Some(start + 12 * SECOND), true));
    query(&mut engine, start + 22 * SECOND);
    // The adapter retains the reading on failure, then publishes Unknown
    // before completing the second attempt. The engine counts no failures.
    engine.complete_activity_query(start + 22 * SECOND, |_| {
        reading(Some(start + 12 * SECOND), true)
    });
    let second = start + 27 * SECOND;
    assert_eq!(due(&engine, start + 22 * SECOND), Some(second));
    query(&mut engine, second);
    engine.observe_evaluation(&reading(None, true));
    assert_eq!(
        engine.observe_time(second, || panic!("still pending")),
        NoOp
    );
    engine.complete_activity_query(second, |_| reading(None, true));
    assert_eq!(due(&engine, second), Some(second));
    assert_eq!(engine.observe_time(second, || true), BlankNow);
}

#[test]
fn native_loss_suspends_queries_and_blanking_but_not_accepted_input_or_power_off() {
    let start = Instant::now();
    let mut engine = InactivityEngine::new_with_power_off_after(10 * SECOND, 3 * SECOND, start);
    engine.observe_evaluation(&reading(None, true));
    query(&mut engine, start + 5 * SECOND);
    engine.observe_evaluation(&ActivityEvaluation::default());
    assert!(!engine.activity_requests().query_pending);
    let input = start + 6 * SECOND;
    engine.observe_activity(UserActivityObserved, input);
    assert_eq!(due(&engine, input), None);
    assert_eq!(engine.observe_time(start + 12 * SECOND, || panic!()), NoOp);
    engine.observe_evaluation(&reading(None, false));
    let expiry = input + 10 * SECOND;
    assert_eq!(due(&engine, start + 12 * SECOND), Some(expiry));
    assert_eq!(engine.observe_time(expiry, || true), BlankNow);
    engine.complete_blank(true, expiry + SECOND);
    engine.observe_evaluation(&ActivityEvaluation::default());
    assert_eq!(
        engine.observe_time(expiry + 4 * SECOND, || panic!()),
        TimedPowerOffNow
    );
}

#[test]
fn delayed_dpms_and_input_use_observation_times_and_measurements_never_wake() {
    let start = Instant::now();
    let mut engine = InactivityEngine::new_with_power_off_after(10 * SECOND, 5 * SECOND, start);
    engine.observe_evaluation(&reading(None, true));
    let input = start + SECOND;
    engine.observe_activity(DesktopActivityObserved, input);
    assert_eq!(engine.observe_provider_idle(start), NoOp);
    assert_eq!(engine.activity_requests().watch_input_from, None);
    query(&mut engine, input + 5 * SECOND);
    let dpms = input + 4 * SECOND;
    assert_eq!(engine.observe_provider_idle(dpms), BlankNow);
    assert_eq!(engine.activity_requests().watch_input_from, Some(dpms));
    assert!(!engine.activity_requests().query_pending);
    let completed = input + 7 * SECOND;
    engine.complete_blank(true, completed);
    engine.observe_evaluation(&reading(Some(completed), true));
    engine.complete_activity_query(completed, |_| panic!("DPMS cancelled the query"));
    assert_eq!(
        engine.observe_activity(UserActivityObserved, dpms - SECOND),
        NoOp
    );
    assert_eq!(due(&engine, completed), Some(completed + 5 * SECOND));
    assert_eq!(
        engine.observe_time(completed + 5 * SECOND, || panic!()),
        TimedPowerOffNow
    );
    assert_eq!(
        engine.observe_activity(UserActivityObserved, dpms + SECOND),
        RestoreNow
    );
    assert_eq!(engine.activity_requests().watch_input_from, None);
}

#[test]
fn lock_requests_coverage_before_slow_blank_and_filters_wakes_by_observation_time() {
    let lock = Instant::now();
    let mut engine = InactivityEngine::new(30 * SECOND, lock);
    assert_eq!(engine.observe_lock(lock), BlankNow);
    let boundary = lock + SECOND;
    assert_eq!(engine.activity_requests().watch_input_from, Some(boundary));
    engine.complete_blank(true, lock + 3 * SECOND / 2);
    engine.observe_evaluation(&reading(Some(lock + 2 * SECOND), true));
    assert_eq!(
        engine.observe_activity(DesktopActivityObserved, boundary - Duration::from_nanos(1)),
        NoOp
    );
    assert_eq!(
        engine.observe_activity(ProviderActive, lock + 3 * SECOND),
        NoOp
    );
    engine.observe_unlock();
    assert_eq!(
        engine.observe_activity(WakeRequested, lock + 4 * SECOND),
        NoOp
    );
    assert!(engine.timed_power_off_pending());
    assert_eq!(engine.activity_requests().watch_input_from, Some(boundary));
    assert_eq!(
        engine.observe_activity(DesktopActivityObserved, boundary),
        RestoreNow
    );
    assert!(!engine.timed_power_off_pending());
    assert_eq!(engine.activity_requests().watch_input_from, None);
}

#[test]
fn accepted_provider_events_cancel_the_watch_and_preserve_their_own_deadline() {
    let start = Instant::now();
    for provider in [ProviderActive, WakeRequested] {
        let mut engine = InactivityEngine::new(10 * SECOND, start);
        assert_eq!(engine.observe_time(start + 10 * SECOND, || true), BlankNow);
        engine.complete_blank(true, start + 11 * SECOND);
        let wake = start + 12 * SECOND;
        assert_eq!(engine.observe_activity(provider, wake), RestoreNow);
        assert_eq!(engine.activity_requests().watch_input_from, None);
        engine.observe_evaluation(&reading(Some(start), false));
        assert_eq!(due(&engine, wake), Some(wake + 10 * SECOND));
    }
}
