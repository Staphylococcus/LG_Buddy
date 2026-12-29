use super::*;
use crate::config::parse_config;
use crate::session::inactivity::{InactivityDecision, InactivityEngine};
use crate::sources::desktop::{AdapterUpdate, PullOutcome, PullRequest, SourceId};
use InhibitionStatus::{Absent, Clear, Inhibited, Unavailable};
use SourceId::{Gnome, KWin, PowerDevil};

const SECOND: Duration = Duration::from_secs(1);
const DELAY: Duration = Duration::from_secs(10);

struct Push;

impl PushInhibition for Push {
    fn is_available(&self) -> bool {
        true
    }
}

struct Pull {
    requests: mpsc::Sender<PullRequest>,
    available: Arc<AtomicBool>,
}

impl PullInhibition for Pull {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn query(&self, request: PullRequest) {
        self.requests.send(request).unwrap();
    }
}

fn push() -> InhibitionCapabilities {
    InhibitionCapabilities {
        push: Some(Arc::new(Push)),
        pull: None,
    }
}

fn pull() -> (InhibitionCapabilities, mpsc::Receiver<PullRequest>) {
    switchable_pull(Arc::new(AtomicBool::new(true)))
}

fn switchable_pull(
    available: Arc<AtomicBool>,
) -> (InhibitionCapabilities, mpsc::Receiver<PullRequest>) {
    let (tx, rx) = mpsc::channel();
    (
        InhibitionCapabilities {
            push: None,
            pull: Some(Arc::new(Pull {
                requests: tx,
                available,
            })),
        },
        rx,
    )
}

fn config(honor: bool) -> Config {
    let mut config =
        parse_config("tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\n").unwrap();
    config.screen_honor_idle_inhibitors = if honor {
        ScreenHonorIdleInhibitorsPolicy::Enabled
    } else {
        ScreenHonorIdleInhibitorsPolicy::Disabled
    };
    config
}

fn update(source: SourceId, at: Instant, status: InhibitionStatus) -> AdapterUpdate {
    let mut update = AdapterUpdate::new(source, at);
    update.inhibition = Some(status);
    update
}

fn apply_measurement(
    gate: &mut Inhibition,
    request: PullRequest,
    at: Instant,
    status: InhibitionStatus,
) {
    let (tx, updates) = mpsc::channel();
    request
        .publish(&tx, update(PowerDevil, at, status))
        .unwrap();
    gate.apply(&updates.try_recv().unwrap());
    request.complete(PullOutcome::Updated);
}

#[test]
fn local_reads_keep_the_same_observation_under_either_preference_without_pulling() {
    let now = Instant::now();
    for honor in [true, false] {
        let (power, calls) = pull();
        let (kwin, other) = pull();
        let mut gate = Inhibition::from_capabilities(
            &config(honor),
            DELAY,
            [(Gnome, push()), (PowerDevil, power), (KWin, kwin)],
        );
        assert!(!gate.blocks_blanking());
        gate.apply(&update(Gnome, now, Inhibited));
        gate.apply(&AdapterUpdate::new(Gnome, now + SECOND));
        for _ in 0..3 {
            let observed = gate.maintained();
            assert!(!observed.allowed);
            assert_eq!(observed.contributions.len(), 1);
            let diag = &observed.contributions[0].diagnostics;
            assert_eq!(diag.status, Inhibited);
            assert_eq!(diag.observed_at, Some(now));
            assert_eq!(gate.blocks_blanking(), honor);
        }
        assert!(calls.try_recv().is_err() && other.try_recv().is_err());
        if !honor {
            assert!(gate.can_blank(now + SECOND));
            assert!(calls.try_recv().is_err() && other.try_recv().is_err());
            gate.configure(&config(true), DELAY);
            assert!(gate.blocks_blanking());
        }
    }
}

#[test]
fn only_a_confirmed_release_delays_the_gate_from_its_observation_time() {
    let start = Instant::now();
    let released = start + SECOND;
    for honor in [true, false] {
        let mut gate = Inhibition::from_capabilities(&config(honor), DELAY, [(Gnome, push())]);
        gate.apply(&update(Gnome, start, Inhibited));
        gate.apply(&update(Gnome, released, Clear));
        gate.apply(&update(Gnome, released + SECOND, Clear));
        assert!(!gate.blocks_blanking());
        assert_eq!(
            gate.maintained().contributions[0]
                .diagnostics
                .last_release_at,
            Some(released)
        );
        let deadline = released + DELAY;
        assert_eq!(gate.can_blank(deadline - Duration::from_nanos(1)), !honor);
        assert!(gate.can_blank(deadline));
    }
}

#[test]
fn loss_and_reappearance_leave_the_existing_denied_deadline_intact() {
    let start = Instant::now();
    let due = start + DELAY;
    for loss in [Absent, Unavailable("disconnected".into())] {
        let mut engine = InactivityEngine::new(DELAY, start);
        let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(Gnome, push())]);
        gate.apply(&update(Gnome, start, Inhibited));
        let before = engine;
        assert_eq!(
            engine.observe_time(due, || gate.can_blank(due)),
            InactivityDecision::NoOp
        );
        assert_eq!(engine, before);
        gate.apply(&update(Gnome, due, loss));
        assert!(!gate.blocks_blanking());
        gate.apply(&update(Gnome, due + SECOND, Clear));
        gate.apply(&update(Gnome, due + SECOND, Clear));
        let now = due + SECOND;
        assert_eq!(
            engine.observe_time(now, || gate.can_blank(now)),
            InactivityDecision::BlankNow
        );
        assert_eq!(gate.diagnostics().unwrap().release_not_before, None);
    }
}

#[test]
fn unchanged_refresh_preserves_the_check_but_push_changes_cancel_it_and_isolate_replies() {
    let now = Instant::now();
    let (power, calls) = pull();
    let mut gate =
        Inhibition::from_capabilities(&config(true), DELAY, [(Gnome, push()), (PowerDevil, power)]);
    gate.apply(&update(Gnome, now, Clear));
    assert!(!gate.can_blank(now));
    let first = calls.try_recv().unwrap();
    gate.apply(&update(Gnome, now + SECOND, Clear));
    assert!(!gate.can_blank(now + SECOND));
    assert!(!first.is_cancelled());
    assert!(calls.try_recv().is_err());

    gate.apply(&update(Gnome, now + SECOND, Inhibited));
    assert!(!gate.can_blank(now + SECOND));
    assert!(first.is_cancelled());
    let second = calls.try_recv().unwrap();
    first.complete(PullOutcome::Unchanged);
    assert!(!gate.can_blank(now + SECOND));
    assert!(gate.diagnostics().unwrap().checking);
    gate.configure(&config(false), DELAY);
    assert!(second.is_cancelled());
    assert!(gate.can_blank(now + SECOND));
    second.complete(PullOutcome::Unchanged);
    gate.configure(&config(true), DELAY);
    assert!(!gate.can_blank(now + SECOND));
    let last = calls.try_recv().unwrap();
    gate.cancel();
    assert!(last.is_cancelled());
}

#[test]
fn repeated_long_unavailability_preserves_the_pending_check() {
    let now = Instant::now();
    for len in [512, 513, 1000] {
        let (power, calls) = pull();
        let mut gate = Inhibition::from_capabilities(
            &config(true),
            DELAY,
            [(Gnome, push()), (PowerDevil, power)],
        );
        let reason = Unavailable("é".repeat(len));
        gate.apply(&update(Gnome, now, reason.clone()));
        assert!(!gate.can_blank(now));
        let request = calls.try_recv().unwrap();
        gate.apply(&update(Gnome, now + SECOND, reason));
        assert!(!request.is_cancelled(), "identical {len}-character refresh");
        assert_eq!(
            gate.maintained().contributions[0].diagnostics.status,
            Unavailable("é".repeat(512))
        );
        assert!(!gate.can_blank(now + SECOND));
        assert!(calls.try_recv().is_err());
        gate.apply(&update(
            Gnome,
            now + SECOND,
            Unavailable("different failure".into()),
        ));
        assert!(request.is_cancelled());
    }
}

#[test]
fn gate_waits_for_the_replacement_owners_reading_from_the_same_pull() {
    for delayed in [false, true] {
        let start = Instant::now();
        let (power, calls) = pull();
        let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
        assert!(!gate.can_blank(start));
        apply_measurement(&mut gate, calls.try_recv().unwrap(), start, Inhibited);
        assert!(!gate.can_blank(start));

        let now = start + SECOND;
        assert!(!gate.can_blank(now));
        let request = calls.try_recv().unwrap();
        let (tx, updates) = mpsc::channel();
        request
            .publish(
                &tx,
                update(PowerDevil, now, Unavailable("owner changed".into())),
            )
            .unwrap();
        request
            .publish(&tx, update(PowerDevil, now, Inhibited))
            .unwrap();
        request.complete(PullOutcome::Updated);
        gate.apply(&updates.try_recv().unwrap());
        if delayed {
            assert!(
                !gate.can_blank(now),
                "the new owner's denial is still queued"
            );
            assert!(gate.diagnostics().unwrap().checking);
        }
        gate.apply(&updates.try_recv().unwrap());
        assert!(!gate.can_blank(now));
        assert!(!gate.diagnostics().unwrap().pull.as_ref().unwrap().allowed);
    }
}

#[test]
fn unchanged_replacement_waits_for_all_publications_from_the_cancelled_check() {
    let now = Instant::now();
    let (power, calls) = pull();
    let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
    let (tx, updates) = mpsc::channel();
    assert!(!gate.can_blank(now));
    let first = calls.try_recv().unwrap();
    first.publish(&tx, update(PowerDevil, now, Absent)).unwrap();
    gate.apply(&updates.try_recv().unwrap());
    first
        .publish(&tx, update(PowerDevil, now, Inhibited))
        .unwrap();
    gate.cancel();
    first.complete(PullOutcome::Updated);
    assert!(!gate.can_blank(now));
    calls.try_recv().unwrap().complete(PullOutcome::Unchanged);
    assert!(!gate.can_blank(now));
    assert!(gate.diagnostics().unwrap().checking);
    gate.apply(&updates.try_recv().unwrap());
    assert!(!gate.can_blank(now));
    assert!(!gate.diagnostics().unwrap().pull.as_ref().unwrap().allowed);
}

#[test]
fn a_confirmed_release_within_the_first_pull_starts_the_delay() {
    let start = Instant::now();
    let released = start + SECOND;
    let (power, calls) = pull();
    let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
    let (tx, updates) = mpsc::channel();
    assert!(!gate.can_blank(start));
    let request = calls.try_recv().unwrap();
    request
        .publish(&tx, update(PowerDevil, start, Inhibited))
        .unwrap();
    request
        .publish(&tx, update(PowerDevil, released, Clear))
        .unwrap();
    request.complete(PullOutcome::Updated);
    gate.apply(&updates.try_recv().unwrap());
    gate.apply(&updates.try_recv().unwrap());
    assert!(!gate.can_blank(released));
    assert_eq!(
        gate.diagnostics().unwrap().release_not_before,
        Some(released + DELAY)
    );
}

#[test]
fn final_gate_waits_for_each_pull_and_uses_the_published_observations_once() {
    let now = Instant::now();
    let (power, calls) = pull();
    let (kwin, other) = pull();
    let mut gate =
        Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power), (KWin, kwin)]);
    assert!(!gate.can_blank(now));
    let (tx, updates) = mpsc::channel();
    let request = calls.try_recv().unwrap();
    request
        .publish(&tx, update(PowerDevil, now, Inhibited))
        .unwrap();
    request.complete(PullOutcome::Updated);
    other.try_recv().unwrap().complete(PullOutcome::Failed);
    // Both completions are ready while the runner still has the update queued.
    assert!(!gate.can_blank(now));
    gate.apply(&updates.try_recv().unwrap());
    assert!(!gate.can_blank(now));
    assert!(!gate.diagnostics().unwrap().pull.as_ref().unwrap().allowed);
    assert!(
        !gate.blocks_blanking(),
        "pull permission only belongs to the final check"
    );
    assert!(!gate.can_blank(now));
    assert!(calls.try_recv().is_err() && other.try_recv().is_err());

    let released = now + SECOND;
    assert!(!gate.can_blank(released));
    apply_measurement(&mut gate, calls.try_recv().unwrap(), released, Clear);
    assert!(!gate.can_blank(released));
    assert!(gate.diagnostics().unwrap().checking);
    other.try_recv().unwrap().complete(PullOutcome::Unchanged);
    assert!(!gate.can_blank(released));
    let deadline = released + DELAY;
    assert_eq!(
        gate.diagnostics().unwrap().release_not_before,
        Some(deadline)
    );
    assert!(!gate.can_blank(deadline));
    calls.try_recv().unwrap().complete(PullOutcome::Unchanged);
    other.try_recv().unwrap().complete(PullOutcome::Failed);
    assert!(gate.can_blank(deadline));
    assert!(!gate.can_blank(deadline));
}

#[test]
fn queued_clear_from_replaced_pull_cannot_satisfy_the_new_check() {
    let now = Instant::now();
    let (power, calls) = pull();
    let mut gate =
        Inhibition::from_capabilities(&config(true), DELAY, [(Gnome, push()), (PowerDevil, power)]);
    let (tx, updates) = mpsc::channel();
    assert!(!gate.can_blank(now));
    let first = calls.try_recv().unwrap();
    tx.send(update(Gnome, now, Absent)).unwrap();
    first.publish(&tx, update(PowerDevil, now, Clear)).unwrap();
    first.complete(PullOutcome::Updated);

    // The GNOME change invalidates the first attempt before its clear reaches the gate.
    gate.apply(&updates.try_recv().unwrap());
    assert!(!gate.can_blank(now));
    let replacement = calls.try_recv().unwrap();
    gate.apply(&updates.try_recv().unwrap());
    replacement
        .publish(&tx, update(PowerDevil, now, Inhibited))
        .unwrap();
    replacement.complete(PullOutcome::Updated);
    assert!(
        !gate.can_blank(now),
        "the replacement observation is still queued"
    );
    assert!(gate.diagnostics().unwrap().checking);

    gate.apply(&updates.try_recv().unwrap());
    assert!(!gate.can_blank(now));
    assert!(!gate.diagnostics().unwrap().pull.as_ref().unwrap().allowed);
}

#[test]
fn unchanged_replacement_waits_for_the_queued_reading_it_confirms() {
    for cancel_before_reply in [false, true] {
        let now = Instant::now();
        let (power, calls) = pull();
        let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
        let (tx, updates) = mpsc::channel();
        assert!(!gate.can_blank(now));
        let first = calls.try_recv().unwrap();
        first
            .publish(&tx, update(PowerDevil, now, Inhibited))
            .unwrap();
        if cancel_before_reply {
            gate.cancel();
            first.complete(PullOutcome::Updated);
        } else {
            first.complete(PullOutcome::Updated);
            gate.cancel();
        }

        assert!(!gate.can_blank(now));
        calls.try_recv().unwrap().complete(PullOutcome::Unchanged);
        assert!(!gate.can_blank(now));
        assert!(gate.diagnostics().unwrap().checking);
        gate.apply(&updates.try_recv().unwrap());
        assert!(!gate.can_blank(now));
        assert!(!gate.diagnostics().unwrap().pull.as_ref().unwrap().allowed);
    }
}

#[test]
fn cancelling_an_in_flight_pull_breaks_continuity_before_clear_recovery() {
    for delayed in [false, true] {
        let now = Instant::now();
        let (power, calls) = pull();
        let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
        assert!(!gate.can_blank(now));
        let (tx, updates) = mpsc::channel();
        let first = calls.try_recv().unwrap();
        first
            .publish(&tx, update(PowerDevil, now, Inhibited))
            .unwrap();
        first.complete(PullOutcome::Updated);
        if delayed {
            gate.cancel();
        } else {
            gate.apply(&updates.try_recv().unwrap());
            assert!(!gate.can_blank(now));
        }

        assert!(!gate.can_blank(now + SECOND));
        let interrupted = calls.try_recv().unwrap();
        gate.cancel();
        assert!(interrupted.is_cancelled());
        interrupted
            .publish(&tx, update(PowerDevil, now + SECOND, Clear))
            .unwrap();
        interrupted.complete(PullOutcome::Updated);
        if delayed {
            gate.apply(&updates.try_recv().unwrap());
        }
        assert!(
            updates.try_recv().is_err(),
            "cancellation must discard the late answer"
        );

        let recovered = now + SECOND * 2;
        assert!(!gate.can_blank(recovered));
        apply_measurement(&mut gate, calls.try_recv().unwrap(), recovered, Clear);
        assert!(
            gate.can_blank(recovered),
            "recovery must not start a release delay"
        );
        assert_eq!(gate.diagnostics().unwrap().release_not_before, None);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Replacement {
    Failed,
    PublishedLoss,
    Offline,
}

#[test]
fn failed_replacement_preserves_the_queued_release() {
    for replacement in [Replacement::Failed, Replacement::PublishedLoss] {
        check_replaced_release(replacement, false);
        check_replaced_release(replacement, true);
    }
}

#[test]
fn unavailable_replacement_preserves_the_queued_release() {
    check_replaced_release(Replacement::Offline, false);
    check_replaced_release(Replacement::Offline, true);
}

fn check_replaced_release(replacement: Replacement, delayed: bool) {
    let start = Instant::now();
    let online = Arc::new(AtomicBool::new(true));
    let (power, calls) = switchable_pull(online.clone());
    let mut gate =
        Inhibition::from_capabilities(&config(true), DELAY, [(Gnome, push()), (PowerDevil, power)]);
    assert!(!gate.can_blank(start));
    apply_measurement(&mut gate, calls.try_recv().unwrap(), start, Inhibited);
    assert!(!gate.can_blank(start));

    let released = start + SECOND;
    assert!(!gate.can_blank(released));
    let first = calls.try_recv().unwrap();
    let (tx, updates) = mpsc::channel();
    tx.send(update(Gnome, released, Absent)).unwrap();
    first
        .publish(&tx, update(PowerDevil, released, Clear))
        .unwrap();
    first.complete(PullOutcome::Updated);
    // The GNOME change cancels the verdict. The release remains in the runner's FIFO.
    gate.apply(&updates.try_recv().unwrap());
    if !delayed {
        gate.apply(&updates.try_recv().unwrap());
    }

    let now = released + SECOND;
    let available = replacement != Replacement::Offline;
    online.store(available, Ordering::Release);
    assert!(!gate.can_blank(now));
    if available {
        let next = calls.try_recv().unwrap();
        if replacement == Replacement::PublishedLoss {
            next.publish(
                &tx,
                update(PowerDevil, now, Unavailable("source lost".into())),
            )
            .unwrap();
        }
        next.complete(PullOutcome::Failed);
        assert!(!gate.can_blank(now));
    } else {
        assert!(calls.try_recv().is_err());
    }
    if delayed {
        assert!(gate.diagnostics().unwrap().checking);
        gate.apply(&updates.try_recv().unwrap());
        assert!(!gate.can_blank(now));
    }
    if replacement == Replacement::PublishedLoss {
        assert!(gate.diagnostics().unwrap().checking);
        gate.apply(&updates.try_recv().unwrap());
        assert!(!gate.can_blank(now));
    }
    let deadline = released + DELAY;
    let result = gate.diagnostics().unwrap();
    assert_eq!(result.release_not_before, Some(deadline));
    let status = &result.pull.as_ref().unwrap().contributions[0]
        .diagnostics
        .status;
    assert!(matches!(status, Unavailable(_)));
    if replacement == Replacement::PublishedLoss {
        assert_eq!(status, &Unavailable("source lost".into()));
    }
    if available {
        assert!(!gate.can_blank(deadline));
        calls.try_recv().unwrap().complete(PullOutcome::Failed);
    }
    assert!(gate.can_blank(deadline));
}

#[test]
fn unchanged_replacement_cannot_turn_queued_recovery_into_release() {
    check_replaced_recovery(false, false);
    check_replaced_recovery(false, true);
}

#[test]
fn another_cancellation_cannot_turn_queued_recovery_into_release() {
    check_replaced_recovery(true, false);
    check_replaced_recovery(true, true);
}

fn check_replaced_recovery(cancel_again: bool, delayed: bool) {
    let start = Instant::now();
    let (power, calls) = pull();
    let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
    assert!(!gate.can_blank(start));
    apply_measurement(&mut gate, calls.try_recv().unwrap(), start, Inhibited);
    assert!(!gate.can_blank(start));
    assert!(!gate.can_blank(start + SECOND));
    let interrupted = calls.try_recv().unwrap();
    gate.cancel();
    assert!(interrupted.is_cancelled());
    interrupted.complete(PullOutcome::Cancelled);

    let recovered = start + SECOND * 2;
    assert!(!gate.can_blank(recovered));
    let recovery = calls.try_recv().unwrap();
    let (tx, updates) = mpsc::channel();
    recovery
        .publish(&tx, update(PowerDevil, recovered, Clear))
        .unwrap();
    recovery.complete(PullOutcome::Updated);
    gate.cancel();
    if !delayed {
        gate.apply(&updates.try_recv().unwrap());
    }
    assert!(!gate.can_blank(recovered));
    let replacement = calls.try_recv().unwrap();
    if cancel_again {
        gate.cancel();
        assert!(replacement.is_cancelled());
        replacement.complete(PullOutcome::Cancelled);
    } else {
        replacement.complete(PullOutcome::Unchanged);
    }
    if delayed {
        if !cancel_again {
            assert!(!gate.can_blank(recovered));
            assert!(gate.diagnostics().unwrap().checking);
        }
        gate.apply(&updates.try_recv().unwrap());
    }
    if cancel_again {
        assert!(!gate.can_blank(recovered));
        calls.try_recv().unwrap().complete(PullOutcome::Unchanged);
    }
    assert!(gate.can_blank(recovered));
    assert_eq!(gate.diagnostics().unwrap().release_not_before, None);
}

#[test]
fn failure_is_neutral_cancellation_has_no_verdict_and_both_break_continuity() {
    let now = Instant::now();
    for (outcome, allowed) in [(PullOutcome::Failed, true), (PullOutcome::Cancelled, false)] {
        let (power, calls) = pull();
        let mut gate = Inhibition::from_capabilities(&config(true), DELAY, [(PowerDevil, power)]);
        assert!(!gate.can_blank(now));
        apply_measurement(&mut gate, calls.try_recv().unwrap(), now, Inhibited);
        assert!(!gate.can_blank(now));

        assert!(!gate.can_blank(now + SECOND));
        calls.try_recv().unwrap().complete(outcome);
        assert_eq!(gate.can_blank(now + SECOND), allowed);
        assert_eq!(gate.diagnostics().unwrap().pull.is_some(), allowed);

        let recovered = now + SECOND * 2;
        assert!(!gate.can_blank(recovered));
        apply_measurement(&mut gate, calls.try_recv().unwrap(), recovered, Clear);
        assert!(gate.can_blank(recovered));
        assert_eq!(gate.diagnostics().unwrap().release_not_before, None);
    }
}

#[test]
fn compacted_push_history_preserves_real_releases_and_recoveries() {
    let now = Instant::now();
    let config = config(true);
    let pending = |prefix: &AdapterUpdate| {
        let (power, calls) = pull();
        let mut gate =
            Inhibition::from_capabilities(&config, DELAY, [(Gnome, push()), (PowerDevil, power)]);
        gate.apply(prefix);
        assert!(!gate.can_blank(now));
        (gate, calls.try_recv().unwrap())
    };
    let statuses = [Clear, Inhibited, Absent, Unavailable("disconnected".into())];
    // Try every five-reading suffix on either side of an existing inhibition.
    // Hold on to the middle observation as if it also reported availability.
    for previous in [Clear, Inhibited] {
        for mut sequence in 0..statuses.len().pow(5) {
            let prefix = update(Gnome, now, previous.clone());
            let readings: [AdapterUpdate; 5] = std::array::from_fn(|i| {
                let status = statuses[sequence % statuses.len()].clone();
                sequence /= statuses.len();
                update(Gnome, now + SECOND * (i as u32 + 1), status)
            });
            let mut keep = [false, false, true, false, false];
            Inhibition::retain_push_history(&readings, &mut keep);
            assert!(keep[2]);
            let (mut full, original) = pending(&prefix);
            let (mut compact, replay) = pending(&prefix);
            for (reading, retain) in readings.iter().zip(keep) {
                full.apply(reading);
                if retain {
                    compact.apply(reading);
                }
            }
            assert_eq!(compact.maintained(), full.maintained(), "{readings:?}");
            assert_eq!(
                replay.is_cancelled(),
                original.is_cancelled(),
                "{readings:?}"
            );
        }
    }
}
