use super::*;
use crate::inhibition::{InhibitionStatus, PullInhibition, PushInhibition};
use crate::session::activity::{
    ActivityObservation, ActivityState, ObservationMode, PullActivity, PushActivity, WakeEvent,
};
use crate::sources::desktop::{
    AdapterUpdate, PullOutcome, PullRequest, SourceAdapter, SourceId, UpdateSender,
};
use std::sync::{atomic::AtomicUsize, Mutex};

const TIMEOUT: Duration = Duration::from_secs(10);

fn honoring_config() -> Config {
    crate::config::parse_config(
        "tv_ip=192.168.1.42
tv_mac=aa:bb:cc:dd:ee:ff
input=HDMI_1
screen_honor_idle_inhibitors=enabled
",
    )
    .unwrap()
}

#[derive(Default)]
struct Probe {
    starts: AtomicUsize,
    stops: AtomicUsize,
    evaluations: AtomicUsize,
    interval: Mutex<Option<Duration>>,
    watch: Mutex<Option<Instant>>,
    query: Mutex<Option<PullRequest>>,
}

impl PushActivity for Probe {
    fn is_available(&self) -> bool {
        self.evaluations.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn set_idle_interval(&self, interval: Duration) {
        *self.interval.lock().unwrap() = Some(interval);
    }
    fn watch_next_input(&self, at: Instant) {
        *self.watch.lock().unwrap() = Some(at);
    }
    fn cancel_input_watch(&self) {
        *self.watch.lock().unwrap() = None;
    }
}
impl PullActivity for Probe {
    fn is_available(&self) -> bool {
        self.evaluations.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn query(&self, request: PullRequest) {
        assert!(self.query.lock().unwrap().replace(request).is_none());
    }
}
impl PullInhibition for Probe {
    fn is_available(&self) -> bool {
        true
    }
    fn query(&self, request: PullRequest) {
        PullActivity::query(self, request);
    }
}
impl PushInhibition for Probe {
    fn is_available(&self) -> bool {
        true
    }
}
struct FakeSource(SourceId, Arc<Probe>, mpsc::Sender<UpdateSender>);
impl SourceAdapter for FakeSource {
    fn id(&self) -> SourceId {
        self.0
    }
    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        (self.0 != SourceId::KWin).then(|| self.1.clone() as Arc<dyn PushActivity>)
    }
    fn pull_activity(&self) -> Option<Arc<dyn PullActivity>> {
        (self.0 != SourceId::KWin).then(|| self.1.clone() as Arc<dyn PullActivity>)
    }
    fn push_inhibition(&self) -> Option<Arc<dyn PushInhibition>> {
        (self.0 == SourceId::Gnome).then(|| self.1.clone() as Arc<dyn PushInhibition>)
    }
    fn pull_inhibition(&self) -> Option<Arc<dyn PullInhibition>> {
        (self.0 == SourceId::KWin).then(|| self.1.clone() as Arc<dyn PullInhibition>)
    }
    fn run(self: Box<Self>, updates: UpdateSender, stop: &AtomicBool) {
        self.1.starts.fetch_add(1, Ordering::SeqCst);
        self.2.send(updates).unwrap();
        while !stop.load(Ordering::Acquire) {
            thread::park();
        }
        self.1.stops.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Screen {
    off: Vec<RuntimeEvent>,
    on: Vec<RuntimeEvent>,
    blocked: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    during_restore: Option<(UpdateSender, AdapterUpdate)>,
}
impl SessionActionExecutor for Screen {
    fn screen_off(&mut self, event: RuntimeEvent) -> Result<ScreenOffResult, RunError> {
        self.off.push(event);
        if let Some((started, resume)) = self.blocked.take() {
            started.send(()).unwrap();
            resume.recv().unwrap();
        }
        Ok(ScreenOffResult {
            output: String::new(),
            blank_succeeded: true,
        })
    }
    fn screen_on(&mut self, event: RuntimeEvent) -> Result<String, RunError> {
        self.on.push(event);
        if let Some((sender, update)) = self.during_restore.take() {
            sender.send(update).unwrap();
        }
        Ok(String::new())
    }
    fn timed_power_off(&mut self, _: RuntimeEvent) -> Result<String, RunError> {
        unreachable!()
    }
    fn before_sleep(&mut self, _: RuntimeEvent) -> Result<String, RunError> {
        unreachable!()
    }
    fn after_resume(&mut self, _: RuntimeEvent) -> Result<String, RunError> {
        unreachable!()
    }
}

struct Fixture {
    start: Instant,
    runner: NativeRunner,
    dispatcher: SessionEventDispatcher<Screen>,
    updates: UpdateSender,
    probes: Vec<Arc<Probe>>,
}
impl Fixture {
    fn new(backend: ScreenBackend) -> Self {
        Self::with_sources(
            backend,
            &[SourceId::Gnome, SourceId::Wayland, SourceId::Gamepad],
        )
    }
    fn with_sources(backend: ScreenBackend, ids: &[SourceId]) -> Self {
        let start = Instant::now();
        let config = honoring_config();
        let (ready, rx) = mpsc::channel();
        let mut probes = Vec::new();
        let sources = ids
            .iter()
            .copied()
            .map(|id| {
                let probe = Arc::new(Probe::default());
                probes.push(probe.clone());
                Box::new(FakeSource(id, probe, ready.clone())) as Box<dyn SourceAdapter>
            })
            .collect();
        let runner = NativeRunner::start(
            backend,
            Some(&config),
            InactivityEngine::new(TIMEOUT, start),
            sources,
        );
        drop(ready);
        let updates = rx.recv().unwrap();
        for _ in 1..probes.len() {
            rx.recv().unwrap();
        }
        Self {
            start,
            runner,
            dispatcher: SessionEventDispatcher::new(Screen::default()),
            updates,
            probes,
        }
    }
    fn at(&self, s: u64) -> Instant {
        self.start + Duration::from_secs(s)
    }
    fn flush(&mut self, s: u64) {
        let now = self.at(s);
        self.runner
            .process_ready(&mut io::sink(), &mut self.dispatcher, || now)
            .unwrap();
    }
    fn dpms(&self, s: u64) {
        self.runner
            .sender
            .send(RunnerMessage::SystemBlank {
                source: EventSource::LinuxDpms,
                observed_at: self.at(s),
            })
            .unwrap();
    }
}
fn reading(at: Instant, mode: ObservationMode) -> AdapterUpdate {
    let mut update = AdapterUpdate::new(SourceId::Gnome, at);
    update.activity = Some(ActivityObservation::Available {
        state: ActivityState::LastActiveAt(at),
        mode,
    });
    update
}
fn input(id: SourceId, at: Instant) -> AdapterUpdate {
    let mut update = AdapterUpdate::new(id, at);
    update.wake = Some(WakeEvent::IndependentInput);
    update
}

#[test]
fn starts_and_stops_once_and_selects_only_desktop_activity() {
    for (backend, selected) in [
        (ScreenBackend::Auto, [true, true, true]),
        (ScreenBackend::Wayland, [false, true, true]),
        (ScreenBackend::Gnome, [true, false, true]),
    ] {
        let mut f = Fixture::new(backend);
        let mut update = input(SourceId::Gnome, f.at(1));
        update.inhibition = Some(InhibitionStatus::Inhibited);
        f.updates.send(update).unwrap();
        f.flush(1);
        assert!(f.runner.inhibition.as_ref().unwrap().blocks_blanking());
        assert_eq!(
            f.runner.engine.time_until_action(f.at(1)),
            Some(Duration::from_secs(if selected[0] { 10 } else { 9 }))
        );
        f.dpms(1);
        f.updates.send(gamepad_input(f.at(2))).unwrap();
        f.flush(2);
        assert_eq!(
            f.runner.activity.evaluate(f.at(2)).latest_activity,
            Some(f.at(2))
        );
        assert_eq!(
            f.dispatcher.executor.on[0].source,
            EventSource::AuxiliaryInput
        );
        drop(f.runner);
        for (probe, selected) in f.probes.iter().zip(selected) {
            assert_eq!(probe.starts.load(Ordering::Acquire), 1);
            assert_eq!(probe.stops.load(Ordering::Acquire), 1);
            assert_eq!(*probe.interval.lock().unwrap(), selected.then_some(TIMEOUT));
        }
    }
}

#[test]
fn combined_change_evaluates_once_and_never_blanks_against_partial_state() {
    let mut f = Fixture::new(ScreenBackend::Gnome);
    let mut update = reading(f.at(0), ObservationMode::PushWithPull);
    update.inhibition = Some(InhibitionStatus::Inhibited);
    let before = f.probes[0].evaluations.load(Ordering::Acquire);
    f.updates.send(update).unwrap();
    // A decision after the mode change alone would request a pull here.
    f.flush(5);
    assert!(f.probes[0].query.lock().unwrap().is_none());
    assert_eq!(f.probes[0].evaluations.load(Ordering::Acquire) - before, 1);
    f.flush(10);
    assert!(f.probes[0].query.lock().unwrap().is_none());
    assert!(f.dispatcher.executor.off.is_empty());
    assert!(f.runner.inhibition.as_ref().unwrap().blocks_blanking());
    assert_eq!(
        f.runner.activity.evaluate(f.at(10)).latest_activity,
        Some(f.start)
    );
}

#[test]
fn source_covers_lock_grace_while_screen_off_is_blocked() {
    let mut f = Fixture::new(ScreenBackend::Gnome);
    let (started, rx) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    f.dispatcher.executor.blocked = Some((started, wait));
    f.runner
        .sender
        .send(RunnerMessage::SessionEvent {
            event: SessionEvent::Lock,
            source: EventSource::LinuxLogind,
            observed_at: f.start,
        })
        .unwrap();
    let updates = f.updates.clone();
    let probe = f.probes[0].clone();
    let threshold = f.at(1);
    thread::scope(|scope| {
        scope.spawn(move || {
            rx.recv().unwrap();
            assert_eq!(*probe.watch.lock().unwrap(), Some(threshold));
            for at in [threshold - Duration::from_millis(1), threshold] {
                updates.send(input(SourceId::Gnome, at)).unwrap();
            }
            resume.send(()).unwrap();
        });
        f.flush(2);
    });
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    assert_eq!(
        f.runner.engine.time_until_action(f.at(2)),
        Some(Duration::from_secs(9))
    );
    assert_eq!(*f.probes[0].watch.lock().unwrap(), None);
}

#[test]
fn dpms_and_input_use_observation_time_in_both_delivery_orders() {
    for dpms_first in [true, false] {
        let mut f = Fixture::new(ScreenBackend::Auto);
        if dpms_first {
            f.dpms(3);
        }
        f.updates
            .send(input(
                SourceId::Wayland,
                f.at(if dpms_first { 2 } else { 4 }),
            ))
            .unwrap();
        if !dpms_first {
            f.dpms(3);
        }
        f.flush(5);
        assert_eq!(f.dispatcher.executor.off.len(), usize::from(dpms_first));
        assert!(f.dispatcher.executor.on.is_empty());
    }
}

#[test]
fn query_completion_consumes_publication_and_loss_cancels_the_next_query() {
    let mut f = Fixture::new(ScreenBackend::Gnome);
    f.updates
        .send(reading(f.start, ObservationMode::PushWithPull))
        .unwrap();
    f.flush(5);
    let request = f.probes[0].query.lock().unwrap().take().unwrap();
    request
        .publish(
            f.updates.as_ref(),
            reading(f.at(3), ObservationMode::PushWithPull),
        )
        .unwrap();
    request.complete(PullOutcome::Updated);
    f.flush(5);
    assert_eq!(
        f.runner.engine.time_until_action(f.at(5)),
        Some(Duration::from_secs(4))
    );
    f.flush(9);
    let pending = f.probes[0].query.lock().unwrap().take().unwrap();
    let mut loss = AdapterUpdate::new(SourceId::Gnome, f.at(10));
    loss.activity = Some(ActivityObservation::Unavailable("disconnected".into()));
    f.updates.send(loss).unwrap();
    f.flush(20);
    assert!(pending.is_cancelled());
    assert!(f.dispatcher.executor.off.is_empty());
    f.updates
        .send(reading(f.at(10), ObservationMode::Push))
        .unwrap();
    f.flush(20);
    assert_eq!(f.dispatcher.executor.off.len(), 1);
}

pub(super) struct Quiet(pub(super) SourceId);
impl SourceAdapter for Quiet {
    fn id(&self) -> SourceId {
        self.0
    }
    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        Some(Arc::new(Probe::default()))
    }
    fn run(self: Box<Self>, _: UpdateSender, _: &AtomicBool) {}
}

#[test]
fn input_cancels_the_gate_but_queued_inhibition_still_precedes_the_next_clear() {
    let mut f = Fixture::with_sources(ScreenBackend::Gnome, &[SourceId::Gnome, SourceId::KWin]);
    f.flush(10);
    let first = f.probes[1].query.lock().unwrap().take().unwrap();
    f.updates.send(input(SourceId::Gnome, f.at(11))).unwrap();
    let mut inhibited = AdapterUpdate::new(SourceId::KWin, f.at(11));
    inhibited.inhibition = Some(InhibitionStatus::Inhibited);
    first.publish(f.updates.as_ref(), inhibited).unwrap();
    f.flush(11);
    assert!(first.is_cancelled());
    first.complete(PullOutcome::Cancelled);
    f.flush(21);
    let second = f.probes[1].query.lock().unwrap().take().unwrap();
    let mut clear = AdapterUpdate::new(SourceId::KWin, f.at(21));
    clear.inhibition = Some(InhibitionStatus::Clear);
    second.publish(f.updates.as_ref(), clear).unwrap();
    second.complete(PullOutcome::Updated);
    f.flush(22);
    assert!(f.dispatcher.executor.off.is_empty());
    let verdict = f
        .runner
        .inhibition
        .as_ref()
        .unwrap()
        .completed_diagnostics()
        .unwrap();
    assert_eq!(
        verdict.pull.as_ref().unwrap().contributions[0]
            .diagnostics
            .last_release_at,
        Some(f.at(21))
    );
}

#[test]
fn shutdown_cancels_in_flight_measurements_before_joining_sources() {
    let mut f = Fixture::new(ScreenBackend::Auto);
    f.updates
        .send(reading(f.start, ObservationMode::PushWithPull))
        .unwrap();
    f.flush(5);
    let pending = f.probes[0].query.lock().unwrap().take().unwrap();
    drop(f.runner);
    assert!(pending.is_cancelled());
    assert_eq!(f.probes[0].stops.load(Ordering::Acquire), 1);
}

#[test]
fn ignored_provider_wake_does_not_discard_delayed_input_from_another_source() {
    let mut f = Fixture::new(ScreenBackend::Auto);
    f.runner
        .sender
        .send(RunnerMessage::SessionEvent {
            event: SessionEvent::Lock,
            source: EventSource::LinuxLogind,
            observed_at: f.start,
        })
        .unwrap();
    let mut provider = AdapterUpdate::new(SourceId::Gnome, f.at(3));
    provider.wake = Some(WakeEvent::WakeRequested);
    f.updates.send(provider).unwrap();
    f.flush(3);
    assert!(f.dispatcher.executor.on.is_empty());
    for id in [SourceId::Wayland, SourceId::Gnome] {
        f.updates.send(input(id, f.at(2))).unwrap();
        f.flush(3);
        assert_eq!(f.dispatcher.executor.on.len(), 1);
    }
    assert_eq!(
        f.runner.engine.time_until_action(f.at(3)),
        Some(Duration::from_secs(9))
    );
}

#[test]
fn resume_replaces_cancelled_powerdevil_work_while_the_first_read_is_busy() {
    struct HeldWorker(Arc<dyn PullInhibition>);
    impl SourceAdapter for HeldWorker {
        fn id(&self) -> SourceId {
            SourceId::PowerDevil
        }
        fn pull_inhibition(&self) -> Option<Arc<dyn PullInhibition>> {
            Some(self.0.clone())
        }
        fn run(self: Box<Self>, _: UpdateSender, _: &AtomicBool) {}
    }
    let powerdevil = KdeSource::new(SourceId::PowerDevil);
    let config = honoring_config();
    let start = Instant::now();
    let mut runner = NativeRunner::start(
        ScreenBackend::Gnome,
        Some(&config),
        InactivityEngine::new(TIMEOUT, start),
        vec![
            Box::new(Quiet(SourceId::Gnome)),
            Box::new(HeldWorker(powerdevil.pull_inhibition().unwrap())),
        ],
    );
    let mut dispatcher = SessionEventDispatcher::new(Screen::default());
    let now = start + TIMEOUT;
    runner
        .process_ready(&mut io::sink(), &mut dispatcher, || now)
        .unwrap();
    let busy = powerdevil.take_request().unwrap();
    // logind invalidates eligibility once on sleep and again on resume.
    for _ in 0..2 {
        runner
            .sender
            .send(RunnerMessage::EligibilityChanged)
            .unwrap();
        runner
            .process_ready(&mut io::sink(), &mut dispatcher, || now)
            .unwrap();
    }
    assert!(busy.is_cancelled());
    busy.complete(PullOutcome::Cancelled);
    let resumed = powerdevil.take_request().unwrap();
    assert!(!resumed.is_cancelled());
    let mut update = AdapterUpdate::new(SourceId::PowerDevil, now);
    update.inhibition = Some(InhibitionStatus::Inhibited);
    resumed.publish(&runner.sender, update).unwrap();
    resumed.complete(PullOutcome::Updated);
    runner
        .process_ready(&mut io::sink(), &mut dispatcher, || now)
        .unwrap();
    assert!(dispatcher.executor.off.is_empty());
    assert!(
        !runner
            .inhibition
            .unwrap()
            .completed_diagnostics()
            .unwrap()
            .can_blank
    );
}

#[test]
fn queued_input_during_restore_precedes_the_next_idle_deadline() {
    let mut f = Fixture::new(ScreenBackend::Auto);
    f.dpms(0);
    f.flush(0);
    f.dispatcher.executor.during_restore =
        Some((f.updates.clone(), input(SourceId::Wayland, f.at(11))));
    f.updates.send(input(SourceId::Gnome, f.at(1))).unwrap();
    // At return from the TV the first input is old enough to blank, but the
    // Wayland input already in the runner's queue moved that deadline.
    f.flush(12);
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    assert_eq!(f.dispatcher.executor.off.len(), 1);
    assert_eq!(
        f.runner.engine.time_until_action(f.at(12)),
        Some(Duration::from_secs(9))
    );
}
