use super::*;
use crate::session::activity::{ActivityState, ObservationMode};
use std::sync::{mpsc, Mutex};
use std::time::Instant;

#[derive(Default)]
struct Controls {
    interval: Option<Duration>,
    watch: Option<Instant>,
}

#[derive(Default)]
struct FakeSource {
    controls: Mutex<Controls>,
    requests: Mutex<Vec<PullRequest>>,
    inhibition_lost: AtomicBool,
}

impl PushActivity for FakeSource {
    fn is_available(&self) -> bool {
        true
    }

    fn set_idle_interval(&self, interval: Duration) {
        self.controls.lock().unwrap().interval = Some(interval);
    }

    fn watch_next_input(&self, not_before: Instant) {
        self.controls.lock().unwrap().watch = Some(not_before);
    }

    fn cancel_input_watch(&self) {
        self.controls.lock().unwrap().watch = None;
    }
}

impl PullActivity for FakeSource {
    fn is_available(&self) -> bool {
        true
    }

    fn query(&self, request: PullRequest) {
        self.requests.lock().unwrap().push(request);
    }
}

impl PushInhibition for FakeSource {
    fn is_available(&self) -> bool {
        !self.inhibition_lost.load(Ordering::Acquire)
    }
}

struct FakeAdapter {
    source: Arc<FakeSource>,
    at: Instant,
    lifecycle: mpsc::Sender<&'static str>,
}

impl SourceAdapter for FakeAdapter {
    fn id(&self) -> SourceId {
        SourceId::Gnome
    }

    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        Some(self.source.clone())
    }

    fn pull_activity(&self) -> Option<Arc<dyn PullActivity>> {
        Some(self.source.clone())
    }

    fn push_inhibition(&self) -> Option<Arc<dyn PushInhibition>> {
        Some(self.source.clone())
    }

    fn run(self: Box<Self>, updates: mpsc::Sender<AdapterUpdate>, stop: &AtomicBool) {
        self.lifecycle.send("started").unwrap();
        let mut update = AdapterUpdate::new(self.id(), self.at);
        update.activity = Some(ActivityObservation::Available {
            state: ActivityState::Active,
            mode: ObservationMode::PushWithPull,
        });
        update.inhibition = Some(InhibitionStatus::Inhibited);
        update.wake = Some(WakeEvent::IndependentInput);
        updates.send(update).unwrap();
        self.source.inhibition_lost.store(true, Ordering::Release);
        let mut loss = AdapterUpdate::new(self.id(), self.at + Duration::from_secs(1));
        loss.inhibition = Some(InhibitionStatus::Unavailable("owner lost".into()));
        updates.send(loss).unwrap();
        while !stop.load(Ordering::Acquire) {
            std::thread::park();
        }
        self.lifecycle.send("stopped").unwrap();
    }
}

#[test]
fn shared_source_starts_once_and_reports_inhibition_loss_without_losing_activity() {
    let at = Instant::now();
    let (lifecycle, events) = mpsc::channel();
    let source = Arc::new(FakeSource::default());
    let adapter: Box<dyn SourceAdapter> = Box::new(FakeAdapter {
        source: source.clone(),
        at,
        lifecycle,
    });
    let activity = adapter.push_activity().unwrap();
    let pull = adapter.pull_activity().unwrap();
    let inhibition = adapter.push_inhibition().unwrap();
    assert!(inhibition.is_available());
    assert!(adapter.pull_inhibition().is_none());
    let interval = Duration::from_secs(300);
    activity.set_idle_interval(interval);

    let (tx, updates) = mpsc::channel();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| adapter.run(tx, &stop));
        let first = updates.recv().unwrap();
        let loss = updates.recv().unwrap();
        let availability = (
            activity.is_available(),
            pull.is_available(),
            inhibition.is_available(),
        );
        stop.store(true, Ordering::Release);
        worker.thread().unpark();
        worker.join().unwrap();

        assert_eq!(first.source, SourceId::Gnome);
        assert_eq!(first.observed_at, at);
        assert_eq!(
            first.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::Active,
                mode: ObservationMode::PushWithPull,
            })
        );
        assert_eq!(first.inhibition, Some(InhibitionStatus::Inhibited));
        assert_eq!(first.wake, Some(WakeEvent::IndependentInput));
        assert_eq!(loss.observed_at, at + Duration::from_secs(1));
        assert!(matches!(
            loss.inhibition,
            Some(InhibitionStatus::Unavailable(_))
        ));
        assert_eq!(loss.activity, None);
        assert_eq!(loss.wake, None);
        assert_eq!(availability, (true, true, false));
    });
    assert_eq!(
        events.into_iter().collect::<Vec<_>>(),
        ["started", "stopped"]
    );
    assert_eq!(source.controls.lock().unwrap().interval, Some(interval));
}

#[test]
fn activity_mode_can_change_without_new_input_or_a_new_activity_time() {
    let last = Instant::now();
    let (publish, updates) = mpsc::channel();
    for (seconds, mode) in [
        (0, ObservationMode::Push),
        (10, ObservationMode::PushWithPull),
    ] {
        let mut update = AdapterUpdate::new(SourceId::Gnome, last + Duration::from_secs(seconds));
        update.activity = Some(ActivityObservation::Available {
            state: ActivityState::LastActiveAt(last),
            mode,
        });
        publish.send(update).unwrap();
    }
    let first = updates.try_recv().unwrap();
    let change = updates.try_recv().unwrap();
    assert_ne!(first.activity, change.activity);
    assert_eq!(
        change.activity,
        Some(ActivityObservation::Available {
            state: ActivityState::LastActiveAt(last),
            mode: ObservationMode::PushWithPull,
        })
    );
    assert_eq!(change.wake, None);
    assert_eq!(change.inhibition, None);
}

#[test]
fn pull_completes_even_without_a_change_or_a_successful_measurement() {
    let source = FakeSource::default();
    let pull: &dyn PullActivity = &source;
    for outcome in [PullOutcome::Unchanged, PullOutcome::Failed] {
        let (request, completion) = PullRequest::new(Arc::new(AtomicBool::new(false)));
        pull.query(request);
        assert_eq!(completion.try_recv(), Err(mpsc::TryRecvError::Empty));
        let pending = source.requests.lock().unwrap().pop().unwrap();
        pending.complete(outcome);
        assert_eq!(completion.recv().unwrap(), outcome);
        assert_eq!(completion.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}

#[test]
fn fresh_pull_and_push_publish_on_the_same_channel_before_completion() {
    struct Inhibitor(mpsc::Sender<PullRequest>);

    impl PullInhibition for Inhibitor {
        fn is_available(&self) -> bool {
            true
        }

        fn query(&self, request: PullRequest) {
            self.0.send(request).unwrap();
        }
    }

    let (publish, updates) = mpsc::channel();
    let (tx, requests) = mpsc::channel();
    let pull: Arc<dyn PullInhibition> = Arc::new(Inhibitor(tx));
    let at = Instant::now();
    let (request, completion) = PullRequest::new(Arc::new(AtomicBool::new(false)));
    pull.query(request);

    let mut push = AdapterUpdate::new(SourceId::Wayland, at);
    push.wake = Some(WakeEvent::IndependentInput);
    publish.send(push.clone()).unwrap();

    // Drive the worker explicitly so the push arrives during the pull.
    let pending = requests.try_recv().unwrap();
    let mut measured = AdapterUpdate::new(SourceId::KWin, at + Duration::from_secs(1));
    measured.inhibition = Some(InhibitionStatus::Clear);
    pending.publish(&publish, measured.clone()).unwrap();

    // Observe both publications while the pull is still pending.
    assert_eq!(updates.try_recv().unwrap(), push);
    assert_eq!(updates.try_recv().unwrap(), measured);
    assert_eq!(completion.try_recv(), Err(mpsc::TryRecvError::Empty));

    pending.complete(PullOutcome::Updated);
    assert_eq!(completion.try_recv().unwrap(), PullOutcome::Updated);
    assert_eq!(updates.try_recv(), Err(mpsc::TryRecvError::Empty));
}

#[test]
fn cancelled_pull_discards_a_late_result() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let (request, completion) = PullRequest::new(cancelled.clone());
    cancelled.store(true, Ordering::Release);
    assert!(request.is_cancelled());
    request.complete(PullOutcome::Unchanged);
    assert_eq!(completion.try_recv().unwrap(), PullOutcome::Cancelled);
}

#[test]
fn push_activity_accepts_and_cancels_the_original_input_threshold() {
    let source = FakeSource::default();
    let activity: &dyn PushActivity = &source;
    let threshold = Instant::now() + Duration::from_secs(1);
    activity.watch_next_input(threshold);
    assert_eq!(source.controls.lock().unwrap().watch, Some(threshold));
    activity.cancel_input_watch();
    assert_eq!(source.controls.lock().unwrap().watch, None);
}
