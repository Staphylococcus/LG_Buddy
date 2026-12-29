use super::*;
use crate::sources::desktop::{AdapterUpdate, PullOutcome, SourceId};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use ActivityState::{Active, LastActiveAt, Unknown};
use ObservationMode::{Push, PushWithPull};
use SourceId::{Gamepad, Gnome, Wayland};

#[derive(Default)]
struct Fake {
    push_offline: AtomicBool,
    pull_offline: AtomicBool,
    interval: Mutex<Option<Duration>>,
    watches: Mutex<Vec<Option<Instant>>>,
    requests: Mutex<Vec<PullRequest>>,
}

impl Fake {
    fn push(self: &Arc<Self>) -> ActivityCapabilities {
        ActivityCapabilities {
            push: Some(self.clone()),
            pull: None,
        }
    }

    fn both(self: &Arc<Self>) -> ActivityCapabilities {
        ActivityCapabilities {
            pull: Some(self.clone()),
            ..self.push()
        }
    }

    fn request(&self) -> PullRequest {
        let mut requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        requests.pop().unwrap()
    }
}

impl PushActivity for Fake {
    fn is_available(&self) -> bool {
        !self.push_offline.load(Ordering::Relaxed)
    }

    fn set_idle_interval(&self, interval: Duration) {
        *self.interval.lock().unwrap() = Some(interval);
    }

    fn watch_next_input(&self, not_before: Instant) {
        self.watches.lock().unwrap().push(Some(not_before));
    }

    fn cancel_input_watch(&self) {
        self.watches.lock().unwrap().push(None);
    }
}

impl crate::inhibition::PushInhibition for Fake {
    fn is_available(&self) -> bool {
        PushActivity::is_available(self)
    }
}

impl PullActivity for Fake {
    fn is_available(&self) -> bool {
        !self.pull_offline.load(Ordering::Relaxed)
    }

    fn query(&self, request: PullRequest) {
        self.requests.lock().unwrap().push(request);
    }
}

fn reading(
    source: SourceId,
    observed_at: Instant,
    state: ActivityState,
    mode: ObservationMode,
) -> AdapterUpdate {
    let mut update = AdapterUpdate::new(source, observed_at);
    update.activity = Some(ActivityObservation::Available { state, mode });
    update
}

fn wake(source: SourceId, at: Instant, event: WakeEvent) -> AdapterUpdate {
    let mut update = AdapterUpdate::new(source, at);
    update.wake = Some(event);
    update
}

#[test]
fn fresh_measurement_refines_only_its_source_while_input_arrives() {
    let start = Instant::now();
    let measured = start + Duration::from_secs(50);
    let sample = start + Duration::from_secs(150);
    for other in [Gamepad, Wayland] {
        let gnome = Arc::new(Fake::default());
        let sibling = Arc::new(Fake::default());
        let mut activity = Activity::new([(Gnome, gnome.both()), (other, sibling.push())]);
        let (tx, updates) = mpsc::channel();
        activity.apply(&reading(Gnome, start, Active, PushWithPull));
        assert_eq!(activity.evaluate(sample).latest_activity, Some(sample));
        activity.query();
        let request = gnome.request();
        assert_eq!(activity.take_query_result(), None);

        let input = start + Duration::from_secs(120);
        let mut push = reading(other, input, LastActiveAt(input), Push);
        push.wake = Some(WakeEvent::IndependentInput);
        tx.send(push).unwrap();
        tx.send(reading(Gnome, sample, LastActiveAt(measured), PushWithPull))
            .unwrap();
        let event = activity.apply(&updates.try_recv().unwrap()).unwrap();
        assert_eq!((event.source, event.observed_at), (other, input));
        assert_eq!(activity.apply(&updates.try_recv().unwrap()), None);
        assert_eq!(activity.take_query_result(), None);
        request.complete(PullOutcome::Updated);
        assert_eq!(
            activity.take_query_result(),
            Some(BTreeMap::from([(Gnome, PullOutcome::Updated)]))
        );
        assert_eq!(activity.evaluate(sample).latest_activity, Some(input));

        activity.apply(&reading(other, sample, Unknown, Push));
        assert_eq!(activity.evaluate(sample).latest_activity, Some(measured));
    }
}

#[test]
fn unchanged_pulls_preserve_ongoing_activity_from_a_push_source() {
    use crate::session::inactivity::{InactivityDecision, InactivityEngine};

    let start = Instant::now();
    let timeout = Duration::from_secs(8);
    let mut engine = InactivityEngine::new(timeout, start);
    let gnome = Arc::new(Fake::default());
    let wayland = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.both()), (Wayland, wayland.push())]);
    for update in [
        reading(Gnome, start, LastActiveAt(start), PushWithPull),
        reading(Wayland, start, Active, Push),
    ] {
        activity.apply(&update);
        engine.observe_evaluation(&activity.evaluate(update.observed_at));
    }

    // Follow the engine's deadlines through the original expiry. Only GNOME
    // receives queries. Neither source publishes another observation.
    let mut now = start;
    let mut queries = Vec::new();
    while now < start + timeout {
        let delay = engine.time_until_action(now).unwrap();
        assert!(!delay.is_zero());
        now += delay;
        assert_eq!(
            engine.observe_deadline(now, || panic!("query directly"), || true),
            InactivityDecision::NoOp,
            "Wayland still reports Active at {:?} after queries at {queries:?}",
            now - start,
        );
        assert!(engine.activity_requests().query_pending);
        activity.query();
        queries.push(now - start);
        assert_eq!(activity.take_query_result(), None);
        gnome.request().complete(PullOutcome::Unchanged);
        assert_eq!(
            activity.take_query_result(),
            Some(BTreeMap::from([(Gnome, PullOutcome::Unchanged)]))
        );
        engine.complete_activity_query(now, |at| activity.evaluate(at));
    }
    assert_eq!(queries, [timeout / 2, timeout]);
    assert_eq!(engine.time_until_action(now), Some(timeout / 2));
}

#[test]
fn inhibition_loss_after_query_cancellation_preserves_ongoing_push_activity() {
    use crate::config::parse_config;
    use crate::inhibition::{
        Inhibition, InhibitionCapabilities,
        InhibitionStatus::{Inhibited, Unavailable},
    };
    use crate::session::inactivity::{InactivityDecision::NoOp, InactivityEngine};

    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let timeout = Duration::from_secs(10);
    let mut engine = InactivityEngine::new(timeout, start);
    let gnome = Arc::new(Fake::default());
    let wayland = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.both()), (Wayland, wayland.push())]);
    let config = parse_config(
        "tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\n\
         screen_honor_idle_inhibitors=enabled\n",
    )
    .unwrap();
    let handles = InhibitionCapabilities {
        push: Some(gnome.clone()),
        pull: None,
    };
    let mut gate = Inhibition::from_capabilities(&config, timeout, [(Gnome, handles)]);
    let mut inhibition = |engine: &mut InactivityEngine, ms, status| {
        let mut update = AdapterUpdate::new(Gnome, at(ms));
        update.inhibition = Some(status);
        gate.apply(&update);
        engine.observe_inhibition(gate.blocks_blanking());
    };

    activity.apply(&reading(Gnome, start, LastActiveAt(start), PushWithPull));
    activity.apply(&reading(Wayland, start, Active, Push));
    engine.observe_evaluation(&activity.evaluate(start));
    inhibition(&mut engine, 0, Inhibited);
    assert_eq!(engine.time_until_action(start), Some(timeout));

    // SessionManager disappears while activity observation remains available.
    let loss = || Unavailable("SessionManager disconnected".into());
    inhibition(&mut engine, 9_500, loss());
    assert_eq!(
        engine.observe_deadline(
            at(9_500),
            || panic!("query directly"),
            || panic!("early gate")
        ),
        NoOp
    );
    assert!(engine.activity_requests().query_pending);
    activity.query();
    let request = gnome.request();
    assert!(!request.is_cancelled());

    inhibition(&mut engine, 9_600, Inhibited);
    assert!(!engine.activity_requests().query_pending);
    activity.cancel_query();
    assert!(request.is_cancelled());
    request.complete(PullOutcome::Cancelled);
    assert_eq!(activity.take_query_result(), None);

    // The rate cap leaves no time for another query before expiry.
    inhibition(&mut engine, 9_700, loss());
    assert!(!gate.blocks_blanking());
    assert_eq!(
        engine.time_until_action(at(9_700)),
        Some(Duration::from_millis(300))
    );
    let expiry = start + timeout;
    assert_eq!(
        engine.observe_deadline(
            expiry,
            || activity.evaluate(expiry),
            || gate.can_blank(expiry)
        ),
        NoOp
    );
    assert!(
        gate.diagnostics().is_none(),
        "ongoing activity precedes the final gate"
    );
    assert!(!engine.activity_requests().query_pending);
    assert_eq!(engine.time_until_action(expiry), Some(timeout / 2));
}

#[test]
fn mode_changes_select_pulls_and_only_observations_replace_readings() {
    let at = Instant::now();
    let later = at + Duration::from_secs(3);
    let gnome = Arc::new(Fake::default());
    let wayland = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.both()), (Wayland, wayland.both())]);
    let state = LastActiveAt(at);
    activity.apply(&reading(Wayland, at, Unknown, Push));
    activity.apply(&reading(Gnome, at, state, Push));
    assert!(!activity.evaluate(later).needs_pull);
    activity.query();
    assert_eq!(activity.take_query_result(), Some(BTreeMap::new()));
    assert_eq!(
        activity.apply(&reading(Gnome, later, state, PushWithPull)),
        None
    );
    assert!(activity.evaluate(later).needs_pull);
    for outcome in [PullOutcome::Unchanged, PullOutcome::Failed] {
        activity.query();
        gnome.request().complete(outcome);
        assert_eq!(
            activity.take_query_result(),
            Some(BTreeMap::from([(Gnome, outcome)]))
        );
        assert_eq!(activity.take_query_result(), None);
        assert_eq!(activity.evaluate(later).latest_activity, Some(at));
    }
    assert!(wayland.requests.lock().unwrap().is_empty());
    activity.apply(&reading(Gnome, later, state, Push));
    assert!(!activity.evaluate(later).needs_pull);
    assert_eq!(activity.evaluate(later).latest_activity, Some(at));
}

#[test]
fn unknown_excludes_only_the_invalid_reading_and_can_recover_by_pull() {
    let at = Instant::now();
    let later = at + Duration::from_secs(1);
    let gnome = Arc::new(Fake::default());
    let pad = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.both()), (Gamepad, pad.push())]);
    activity.apply(&reading(Gamepad, at, LastActiveAt(at), Push));
    let gnome_reading = |state| reading(Gnome, later, state, PushWithPull);
    activity.apply(&gnome_reading(Active));
    activity.query();
    let failed = gnome.request();
    activity.apply(&gnome_reading(Unknown));
    failed.complete(PullOutcome::Failed);
    assert_eq!(
        activity.take_query_result().unwrap()[&Gnome],
        PullOutcome::Failed
    );
    assert_eq!(
        activity.evaluate(later),
        ActivityEvaluation {
            latest_activity: Some(at),
            native_available: true,
            needs_pull: true
        }
    );
    activity.query();
    let recovered = gnome.request();
    activity.apply(&gnome_reading(LastActiveAt(later)));
    recovered.complete(PullOutcome::Updated);
    assert_eq!(activity.evaluate(later).latest_activity, Some(later));
}

#[test]
fn cancelled_replies_cannot_complete_the_next_query_or_replace_sibling_results() {
    let at = Instant::now();
    let gnome = Arc::new(Fake::default());
    let wayland = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.both()), (Wayland, wayland.both())]);
    for source in [Gnome, Wayland] {
        activity.apply(&reading(source, at, Active, PushWithPull));
    }
    activity.query();
    let old = [gnome.request(), wayland.request()];
    activity.cancel_query();
    activity.query();
    for request in old {
        assert!(request.is_cancelled());
        request.complete(PullOutcome::Updated);
    }
    wayland.request().complete(PullOutcome::Unchanged);
    assert_eq!(activity.take_query_result(), None);
    gnome.request().complete(PullOutcome::Failed);
    assert_eq!(
        activity.take_query_result(),
        Some(BTreeMap::from([
            (Gnome, PullOutcome::Failed),
            (Wayland, PullOutcome::Unchanged),
        ]))
    );
}

#[test]
fn quiet_native_source_and_native_loss_are_distinct_even_with_gamepad_input() {
    let at = Instant::now();
    let native = Arc::new(Fake::default());
    let pad = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, native.both()), (Gamepad, pad.push())]);
    assert_eq!(
        activity.evaluate(at),
        ActivityEvaluation {
            latest_activity: None,
            needs_pull: false,
            native_available: true
        }
    );
    activity.apply(&reading(Gnome, at, Active, PushWithPull));
    activity.apply(&reading(Gamepad, at, LastActiveAt(at), Push));
    let mut lost = AdapterUpdate::new(Gnome, at);
    lost.activity = Some(ActivityObservation::Unavailable("disconnected".into()));
    activity.apply(&lost);
    assert_eq!(
        activity.evaluate(at + Duration::from_secs(5)),
        ActivityEvaluation {
            latest_activity: Some(at),
            needs_pull: false,
            native_available: false
        }
    );
    activity.query();
    assert_eq!(activity.take_query_result(), Some(BTreeMap::new()));
    activity.apply(&reading(Gnome, at, Unknown, Push));
    assert!(activity.evaluate(at).native_available);
}

#[test]
fn only_first_eligible_input_fulfills_a_shared_watch_and_wakes_stay_distinct() {
    let start = Instant::now();
    let threshold = start + Duration::from_secs(1);
    let gnome = Arc::new(Fake::default());
    let pad = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.push()), (Gamepad, pad.push())]);
    let interval = Duration::from_secs(300);
    activity.set_idle_interval(interval);
    activity.watch_next_input(threshold);
    for source in [&gnome, &pad] {
        assert_eq!(*source.interval.lock().unwrap(), Some(interval));
        assert_eq!(*source.watches.lock().unwrap(), [Some(threshold)]);
    }

    for (source, observed_at, event, fulfills_watch) in [
        (Gnome, start, WakeEvent::IndependentInput, false),
        (Gnome, threshold, WakeEvent::ProviderActive, false),
        (Gnome, threshold, WakeEvent::WakeRequested, false),
        (Gamepad, threshold, WakeEvent::IndependentInput, true),
        (Gnome, threshold, WakeEvent::IndependentInput, false),
    ] {
        assert_eq!(
            activity.apply(&wake(source, observed_at, event)),
            Some(WakeObservation {
                source,
                observed_at,
                event,
                fulfills_watch
            })
        );
    }
    assert_eq!(*gnome.watches.lock().unwrap(), [Some(threshold), None]);
    assert_eq!(activity.evaluate(threshold).latest_activity, None);
}

#[test]
fn queued_input_fulfills_and_cancels_the_replacement_watch_on_every_source() {
    let first = Instant::now();
    let replacement = first + Duration::from_secs(1);
    let observed_at = first + Duration::from_secs(2);
    let gnome = Arc::new(Fake::default());
    let pad = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.push()), (Gamepad, pad.push())]);
    let (tx, updates) = mpsc::channel();

    activity.watch_next_input(first);
    tx.send(wake(Gnome, observed_at, WakeEvent::IndependentInput))
        .unwrap();
    // Replace the watch while the GNOME observation is still in the queue.
    activity.watch_next_input(replacement);
    for source in [&gnome, &pad] {
        assert_eq!(
            *source.watches.lock().unwrap(),
            [Some(first), None, Some(replacement)]
        );
    }

    assert_eq!(
        activity.apply(&updates.try_recv().unwrap()),
        Some(WakeObservation {
            source: Gnome,
            observed_at,
            event: WakeEvent::IndependentInput,
            fulfills_watch: true,
        })
    );
    for source in [&gnome, &pad] {
        assert_eq!(
            *source.watches.lock().unwrap(),
            [Some(first), None, Some(replacement), None]
        );
    }
    let next = wake(Gamepad, observed_at, WakeEvent::IndependentInput);
    assert!(!activity.apply(&next).unwrap().fulfills_watch);
}

#[test]
fn cancelling_the_watch_keeps_the_ordinary_input_stream() {
    let at = Instant::now();
    let native = Arc::new(Fake::default());
    let mut activity = Activity::new([(Wayland, native.push())]);
    activity.watch_next_input(at);
    activity.cancel_input_watch();
    assert_eq!(*native.watches.lock().unwrap(), [Some(at), None]);
    let input = activity
        .apply(&wake(Wayland, at, WakeEvent::IndependentInput))
        .unwrap();
    assert!(!input.fulfills_watch);
}

#[test]
fn unavailable_pull_does_not_disable_push_or_erase_the_current_reading() {
    let at = Instant::now();
    let gnome = Arc::new(Fake::default());
    let mut activity = Activity::new([(Gnome, gnome.both())]);
    activity.apply(&reading(Gnome, at, LastActiveAt(at), PushWithPull));
    gnome.pull_offline.store(true, Ordering::Relaxed);
    activity.query();
    assert_eq!(activity.take_query_result(), Some(BTreeMap::new()));
    assert_eq!(
        activity.evaluate(at),
        ActivityEvaluation {
            latest_activity: Some(at),
            native_available: true,
            needs_pull: false
        }
    );
    gnome.pull_offline.store(false, Ordering::Relaxed);
    assert!(activity.evaluate(at).needs_pull);
}

#[test]
fn a_recovered_source_joins_the_existing_watch_without_rearming_on_each_update() {
    let at = Instant::now();
    let threshold = at + Duration::from_secs(1);
    let native = Arc::new(Fake::default());
    native.push_offline.store(true, Ordering::Relaxed);
    let mut activity = Activity::new([(Wayland, native.push())]);
    activity.watch_next_input(threshold);
    assert!(!activity.evaluate(at).native_available);
    assert!(native.watches.lock().unwrap().is_empty());
    native.push_offline.store(false, Ordering::Relaxed);
    activity.apply(&reading(Wayland, at, Unknown, Push));
    activity.apply(&reading(Wayland, threshold, LastActiveAt(at), Push));
    assert_eq!(*native.watches.lock().unwrap(), [Some(threshold)]);
    activity.cancel_input_watch();
    assert_eq!(*native.watches.lock().unwrap(), [Some(threshold), None]);
}

#[test]
fn omitted_activity_and_unselected_sources_do_not_change_the_verdict_or_watch() {
    let at = Instant::now();
    let wayland = Arc::new(Fake::default());
    let mut activity = Activity::new([(Wayland, wayland.push())]);
    activity.apply(&reading(Wayland, at, LastActiveAt(at), Push));
    activity.watch_next_input(at);
    let later = at + Duration::from_secs(2);
    let mut update = reading(Gnome, later, Active, PushWithPull);
    update.wake = Some(WakeEvent::IndependentInput);
    assert_eq!(activity.apply(&update), None);
    activity.apply(&wake(Wayland, later, WakeEvent::ProviderActive));
    assert_eq!(activity.evaluate(later).latest_activity, Some(at));
    assert!(
        activity
            .apply(&wake(Wayland, later, WakeEvent::IndependentInput))
            .unwrap()
            .fulfills_watch
    );
}
