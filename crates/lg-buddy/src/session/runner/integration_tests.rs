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
    offline: AtomicBool,
    interval: Mutex<Option<Duration>>,
    watch: Mutex<Option<Instant>>,
    query: Mutex<Option<PullRequest>>,
}

impl PushActivity for Probe {
    fn is_available(&self) -> bool {
        !self.offline.load(Ordering::Acquire)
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
        !self.offline.load(Ordering::Acquire)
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
    clock: Option<Arc<Mutex<Instant>>>,
    power_off: Vec<RuntimeEvent>,
    off: Vec<RuntimeEvent>,
    on: Vec<RuntimeEvent>,
    restore: Option<Box<dyn Fn(RuntimeEvent)>>,
    blocked: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    during_restore: Option<(UpdateSender, AdapterUpdate)>,
    stalled: bool,
}
impl SessionActionExecutor for Screen {
    fn blank_completed_at(&self) -> Instant {
        self.clock
            .as_ref()
            .map_or_else(Instant::now, |clock| *clock.lock().unwrap())
    }

    fn screen_off(&mut self, event: RuntimeEvent) -> Result<ScreenOffResult, RunError> {
        self.off.push(event);
        if let Some((started, resume)) = self.blocked.take() {
            started.send(()).unwrap();
            // The test drives event time. This watchdog only releases a
            // blocked sender on regression so the worker can still join.
            self.stalled = resume.recv_timeout(Duration::from_secs(5)).is_err();
        }
        Ok(ScreenOffResult {
            output: String::new(),
            blank_succeeded: true,
        })
    }
    fn screen_on(&mut self, event: RuntimeEvent) -> Result<String, RunError> {
        self.on.push(event);
        if let Some(restore) = &self.restore {
            restore(event);
        }
        if let Some((sender, update)) = self.during_restore.take() {
            sender.send(update).unwrap();
        }
        Ok(String::new())
    }
    fn timed_power_off(&mut self, event: RuntimeEvent) -> Result<String, RunError> {
        assert!(self.clock.is_some(), "unexpected timed power-off");
        self.power_off.push(event);
        Ok(String::new())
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
    let before = f.runner.engine.update_count;
    f.updates.send(update).unwrap();
    // A decision after the mode change alone would request a pull here.
    f.flush(5);
    assert!(f.probes[0].query.lock().unwrap().is_none());
    assert_eq!(f.runner.engine.update_count - before, 1);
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
    check_lock_grace_with_backlog(native::QUEUE_SIZE - 1);
}

#[test]
fn full_queue_before_first_wake_still_allows_rearming_across_lock_grace() {
    check_lock_grace_with_backlog(native::QUEUE_SIZE);
}

fn check_lock_grace_with_backlog(occupied: usize) {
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
    let sender = f.runner.sender.clone();
    let probe = f.probes[0].clone();
    let threshold = f.at(1);
    thread::scope(|scope| {
        scope.spawn(move || {
            rx.recv().unwrap();
            assert_eq!(*probe.watch.lock().unwrap(), Some(threshold));
            // The runner cannot drain any messages until we release screen_off.
            // Fill the backlog before Mutter publishes its first firing.
            for _ in 0..occupied {
                sender
                    .send(RunnerMessage::Diagnostic("monitor busy".into()))
                    .unwrap();
            }
            // Mutter can rearm only after each publication returns.
            let start = threshold - Duration::from_secs(1);
            let firings = 2 * native::QUEUE_SIZE as u32;
            let spacing = Duration::from_secs(1) / (firings + 1);
            for i in 1..=firings {
                let at = start + spacing * i;
                updates.send(input(SourceId::Gnome, at)).unwrap();
            }
            updates.send(input(SourceId::Gnome, threshold)).unwrap();
            let _ = resume.send(());
        });
        f.flush(2);
    });
    assert!(
        !f.dispatcher.executor.stalled,
        "Mutter could not rearm during screen_off"
    );
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    assert_eq!(
        f.runner.engine.time_until_action(f.at(2)),
        Some(Duration::from_secs(9))
    );
    assert_eq!(*f.probes[0].watch.lock().unwrap(), None);
}

#[test]
fn saturated_queue_preserves_aggressive_restore_across_mutter_replacement() {
    use crate::config::{MacAddress, ScreenRestorePolicy};
    use crate::events::RuntimeEventKind;
    use crate::screen::{run_screen_on_with_event, ScreenOnDeps};
    use crate::sources::desktop::gnome::worker_tests::wakes_across_mutter_replacement;
    use crate::tv::test_support::FakeTvClient;

    struct NoFallback;
    impl crate::wol::WakeOnLanSender for NoFallback {
        fn send_magic_packet(&self, _: &MacAddress) -> Result<(), crate::wol::WakeOnLanError> {
            panic!("direct unblank should succeed")
        }
    }

    // Compare the same wake sequence before and after repeated compaction.
    // At equal timestamps, the watch change still separates the two bursts.
    let tick = Duration::from_millis(10);
    for (refreshes, step) in [
        (0, tick),
        (native::QUEUE_SIZE, tick),
        (native::QUEUE_SIZE, Duration::ZERO),
    ] {
        let mut f = Fixture::with_sources(ScreenBackend::Gnome, &[SourceId::Gnome]);
        let mut config = honoring_config();
        config.screen_restore_policy = ScreenRestorePolicy::Aggressive;
        let marker = ScreenOwnershipMarker::new(
            std::env::temp_dir().join(format!("lg-buddy-no-marker-{}", std::process::id())),
        );
        assert!(!marker.exists());
        let tv = FakeTvClient::new("aggressive-restore");
        tv.set_screen_on(false);
        let client = tv.clone();
        f.dispatcher.executor.restore = Some(Box::new(move |event| {
            run_screen_on_with_event(
                &mut io::sink(),
                &config,
                &marker,
                ScreenOnDeps {
                    tv_client: &client,
                    wol_sender: &NoFallback,
                    sleeper: &crate::screen::ThreadSleeper,
                    phase_provider: &mut crate::runtime_phase::NoopRuntimePhaseProvider,
                    lifecycle_status: &crate::screen::NoopSystemLifecycleStatusProvider,
                },
                event,
            )
            .unwrap();
        }));

        // Initial watch readiness and IsInhibited fill the final two FIFO slots.
        for _ in 0..native::QUEUE_SIZE - 2 {
            f.runner
                .sender
                .send(RunnerMessage::Diagnostic("busy".into()))
                .unwrap();
        }
        let events = wakes_across_mutter_replacement(refreshes, step);
        let [_, _, first, loss, ready, input, last, ..] = events.as_slice() else {
            panic!("missing worker updates");
        };
        assert_eq!(first.wake, Some(WakeEvent::WakeRequested));
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert!(matches!(
            ready.activity,
            Some(ActivityObservation::Available { .. })
        ));
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
        assert_eq!(last.wake, Some(WakeEvent::WakeRequested));
        let latest = last.observed_at;
        let now = events.last().unwrap().observed_at;
        for update in events {
            f.updates.send(update).unwrap();
        }
        f.runner
            .process_ready(&mut io::sink(), &mut f.dispatcher, || now)
            .unwrap();
        assert_eq!(
            f.dispatcher.executor.on,
            [RuntimeEvent::new(
                EventSource::DesktopSession,
                RuntimeEventKind::ScreenWakeRequested,
            )],
            "refreshes={refreshes}, step={step:?}"
        );
        assert!(tv.state_snapshot().screen_on);
        assert_eq!(
            f.runner.engine.time_until_action(now),
            Some(latest + TIMEOUT - now)
        );
    }
}

#[test]
fn full_queue_keeps_inhibition_and_dpms_ahead_of_the_next_wake() {
    let mut f = Fixture::new(ScreenBackend::Auto);
    for _ in 0..native::QUEUE_SIZE - 2 {
        f.runner
            .sender
            .send(RunnerMessage::Diagnostic("monitor busy".into()))
            .unwrap();
    }
    let mut inhibited = AdapterUpdate::new(SourceId::Gnome, f.at(1));
    inhibited.inhibition = Some(InhibitionStatus::Inhibited);
    f.updates.send(inhibited).unwrap();
    f.dpms(2);

    let (published, done) = mpsc::channel();
    let updates = f.updates.clone();
    let wake = input(SourceId::Wayland, f.at(3));
    thread::scope(|scope| {
        scope.spawn(move || {
            updates.send(wake).unwrap();
            let _ = published.send(());
        });
        // Only a watchdog: let the consumer drain even on a regression.
        let result = done.recv_timeout(Duration::from_secs(5));
        f.flush(4);
        result.expect("wake publication waited for the consumer");
    });
    assert!(f.runner.inhibition.as_ref().unwrap().blocks_blanking());
    assert_eq!(f.dispatcher.executor.off.len(), 1);
    assert_eq!(f.dispatcher.executor.off[0].source, EventSource::LinuxDpms);
    assert_eq!(f.dispatcher.executor.on.len(), 1);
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

#[test]
fn desktop_bursts_on_each_side_of_dpms_keep_their_own_order() {
    let mut f = Fixture::new(ScreenBackend::Auto);
    f.updates.send(input(SourceId::Gnome, f.at(1))).unwrap();
    f.dpms(2);
    f.updates.send(input(SourceId::Gnome, f.at(3))).unwrap();
    f.flush(4);
    assert_eq!(f.dispatcher.executor.off.len(), 1);
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    assert_eq!(
        f.runner.engine.time_until_action(f.at(4)),
        Some(Duration::from_secs(9))
    );
}

#[test]
fn ownership_marker_installs_the_initial_watch_including_late_availability() {
    for offline in [false, true] {
        let start = Instant::now();
        let probe = Arc::new(Probe::default());
        probe.offline.store(offline, Ordering::Release);
        let (ready, rx) = mpsc::channel();
        let mut runner = NativeRunner::start(
            ScreenBackend::Gnome,
            None,
            InactivityEngine::new_with_restore_pending(TIMEOUT, start),
            vec![Box::new(FakeSource(SourceId::Gnome, probe.clone(), ready))],
        );
        let updates = rx.recv().unwrap();
        let mut dispatcher = SessionEventDispatcher::new(Screen::default());
        let at = start + Duration::from_secs(1);
        if offline {
            assert_eq!(*probe.watch.lock().unwrap(), None);
            probe.offline.store(false, Ordering::Release);
            let mut available = AdapterUpdate::new(SourceId::Gnome, at);
            available.activity = Some(ActivityObservation::Available {
                state: ActivityState::Unknown,
                mode: ObservationMode::Push,
            });
            updates.send(available).unwrap();
            runner
                .process_ready(&mut io::sink(), &mut dispatcher, || at)
                .unwrap();
        }
        assert_eq!(*probe.watch.lock().unwrap(), Some(start));
        assert!(dispatcher.executor.on.is_empty());
        updates.send(input(SourceId::Gnome, at)).unwrap();
        runner
            .process_ready(&mut io::sink(), &mut dispatcher, || at)
            .unwrap();
        assert_eq!(dispatcher.executor.on.len(), 1);
        assert_eq!(*probe.watch.lock().unwrap(), None);
    }
}

fn gnome_offline(at: Instant) -> AdapterUpdate {
    let mut loss = AdapterUpdate::new(SourceId::Gnome, at);
    loss.activity = Some(ActivityObservation::Unavailable("GNOME absent".into()));
    loss
}

fn denied_with_wayland_active() -> Fixture {
    let mut f = Fixture::with_sources(
        ScreenBackend::Auto,
        &[SourceId::Gnome, SourceId::Wayland, SourceId::KWin],
    );
    f.updates.send(gnome_offline(f.at(8))).unwrap();
    f.flush(10);
    let first = f.probes[2].query.lock().unwrap().take().unwrap();
    let mut inhibited = AdapterUpdate::new(SourceId::KWin, f.at(10));
    inhibited.inhibition = Some(InhibitionStatus::Inhibited);
    first.publish(f.updates.as_ref(), inhibited).unwrap();
    first.complete(PullOutcome::Updated);
    f.flush(10);
    assert!(
        !f.runner
            .inhibition
            .as_ref()
            .unwrap()
            .completed_diagnostics()
            .unwrap()
            .can_blank
    );
    f
}

#[test]
fn repeated_gnome_failure_preserves_kwin_denial_and_retry_deadline() {
    let mut f = denied_with_wayland_active();
    let denied = f
        .runner
        .inhibition
        .as_ref()
        .unwrap()
        .completed_diagnostics()
        .cloned();
    f.updates.send(gnome_offline(f.at(10))).unwrap();
    f.flush(10);
    assert!(
        f.probes[2].query.lock().unwrap().is_none(),
        "denial must survive until t=11"
    );
    let gate = f.runner.inhibition.as_ref().unwrap();
    assert_eq!(gate.completed_diagnostics(), denied.as_ref());
    assert_eq!(gate.pull_retry_at(), Some(f.at(11)));
    f.flush(11);
    assert!(f.probes[2].query.lock().unwrap().is_some());
}

#[test]
fn first_gnome_readiness_and_recovery_replace_the_pending_inhibition_check() {
    for published_loss in [false, true] {
        let mut f = Fixture::with_sources(
            ScreenBackend::Auto,
            &[SourceId::Gnome, SourceId::Wayland, SourceId::KWin],
        );
        f.probes[0].offline.store(true, Ordering::Release);
        if published_loss {
            f.updates.send(gnome_offline(f.at(8))).unwrap();
        }
        // Only Wayland is available at the blanking deadline.
        f.flush(10);
        let pending = f.probes[2].query.lock().unwrap().take().unwrap();
        f.probes[0].offline.store(false, Ordering::Release);
        let mut ready = AdapterUpdate::new(SourceId::Gnome, f.at(11));
        ready.activity = Some(ActivityObservation::Available {
            state: ActivityState::Unknown,
            mode: ObservationMode::Push,
        });
        f.updates.send(ready).unwrap();
        f.flush(11);
        assert!(pending.is_cancelled());
        assert!(f.probes[2].query.lock().unwrap().is_some());
        assert!(f.dispatcher.executor.off.is_empty());
    }
}

#[test]
fn repeated_gnome_failure_during_kwin_read_preserves_release_delay() {
    let mut f = denied_with_wayland_active();
    f.flush(11);
    let pending = f.probes[2].query.lock().unwrap().take().unwrap();
    f.updates.send(gnome_offline(f.at(12))).unwrap();
    f.flush(12);
    assert!(!pending.is_cancelled());
    let mut clear = AdapterUpdate::new(SourceId::KWin, f.at(12));
    clear.inhibition = Some(InhibitionStatus::Clear);
    pending.publish(f.updates.as_ref(), clear).unwrap();
    pending.complete(PullOutcome::Updated);
    f.flush(12);
    let verdict = f
        .runner
        .inhibition
        .as_ref()
        .unwrap()
        .completed_diagnostics()
        .unwrap();
    assert_eq!(verdict.release_not_before, Some(f.at(22)));
    assert!(f.dispatcher.executor.off.is_empty());
}

#[test]
fn overlapping_sources_preserve_times_and_do_not_overwrite_newer_input() {
    let (sender, receiver) = RunnerSender::channel();
    let start = Instant::now();
    let latest = start + Duration::from_secs(1);
    let gnome = input(SourceId::Gnome, latest);
    let wayland = input(SourceId::Wayland, latest);
    for update in [
        gnome.clone(),
        input(SourceId::Gnome, start),
        wayland.clone(),
    ] {
        sender.send(RunnerMessage::Update(update)).unwrap();
    }
    let RunnerMessage::DesktopBatch(batch) = receiver.try_recv().unwrap() else {
        panic!("expected a wake batch")
    };
    let wakes = batch.take();
    assert_eq!(wakes, vec![gnome, wayland]);
    assert!(receiver.try_recv().is_none());
    let mut history = ActivityContributions::default();
    for update in wakes {
        assert!(history.record(&update));
    }
    assert!(!history.record(&input(SourceId::Gnome, start)));
    assert_eq!(history.latest_activity(SourceId::Gnome), Some(latest));
}

#[test]
fn first_observation_is_delivered_without_registration_or_readiness() {
    let mut f = Fixture::new(ScreenBackend::Wayland);
    f.dpms(0);
    f.updates.send(input(SourceId::Wayland, f.at(1))).unwrap();
    f.flush(1);
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    assert_eq!(
        f.dispatcher.executor.on[0].source,
        EventSource::DesktopSession
    );
}

fn fill_queue_with_cancellation_first(f: &Fixture) {
    // The trailing wake leaves all 64 ordinary slots occupied when the runner
    // dequeues EligibilityChanged. It must cancel the query before freeing space.
    f.runner
        .sender
        .send(RunnerMessage::EligibilityChanged)
        .unwrap();
    for i in 1..native::QUEUE_SIZE {
        f.runner
            .sender
            .send(RunnerMessage::Diagnostic(format!("busy {i}")))
            .unwrap();
    }
}

fn cancel_while_publishing(
    f: &mut Fixture,
    now: u64,
    interrupted: PullRequest,
    late: AdapterUpdate,
) {
    fill_queue_with_cancellation_first(f);
    let mut provider = AdapterUpdate::new(SourceId::Gnome, f.at(now));
    provider.wake = Some(WakeEvent::WakeRequested);
    f.updates.send(provider).unwrap();
    let observed = f.runner.sender.observe_space_wait();
    let updates = f.updates.clone();
    thread::scope(|s| {
        s.spawn(move || {
            interrupted.publish(updates.as_ref(), late).unwrap();
            assert!(interrupted.is_cancelled());
            interrupted.complete(PullOutcome::Updated);
        });
        let waiting = observed.recv_timeout(Duration::from_secs(5));
        f.flush(now);
        waiting.expect("publisher entered the full queue wait");
    });
}

#[test]
fn cancel_during_queue_wait_discards_late_activity() {
    let mut f = Fixture::new(ScreenBackend::Gnome);
    f.updates
        .send(reading(f.start, ObservationMode::PushWithPull))
        .unwrap();
    f.flush(5);
    let interrupted = f.probes[0].query.lock().unwrap().take().unwrap();
    let late = reading(f.at(4), ObservationMode::Push);
    cancel_while_publishing(&mut f, 5, interrupted, late);
    f.flush(5);
    assert_eq!(
        f.runner.activity.evaluate(f.at(5)).latest_activity,
        Some(f.start)
    );
}

#[test]
fn gnome_measurement_cancelled_under_saturation_cannot_resurface_on_release() {
    use crate::session::activity::Activity;
    use crate::sources::desktop::gnome::worker_tests::with_runner_queue;
    let mut f = Fixture::with_sources(ScreenBackend::Gnome, &[SourceId::Gnome]);
    let mut config = honoring_config();
    config.screen_honor_idle_inhibitors = crate::config::ScreenHonorIdleInhibitorsPolicy::Disabled;
    f.runner
        .inhibition
        .as_mut()
        .unwrap()
        .configure(&config, TIMEOUT);

    with_runner_queue(f.start, f.updates.clone(), |session, handles| {
        f.runner.activity = Activity::new([(SourceId::Gnome, handles)]);
        f.flush(5);
        assert!(f.runner.engine.activity_requests().query_pending);
        fill_queue_with_cancellation_first(&f);
        let observed = f.runner.sender.observe_space_wait();
        session.reply_to_saturated_query();
        let waiting = observed.recv_timeout(Duration::from_secs(5));
        f.flush(5);
        assert_eq!(f.runner.activity.evaluate(f.at(5)).latest_activity, None);
        waiting.expect("GNOME pull must wait for an ordinary slot");
        // A subsequent real IsInhibited result republishes the adapter's own
        // reading, independently checking that the worker discarded the sample.
        let release = session.release_inhibitor();
        assert_eq!(
            release.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::Unknown,
                mode: ObservationMode::Push
            })
        );
        f.flush(5);
        assert_eq!(f.runner.activity.evaluate(f.at(5)).latest_activity, None);
        assert!(!f.runner.activity.evaluate(f.at(5)).needs_pull);
        assert_eq!(
            f.runner
                .inhibition
                .as_ref()
                .unwrap()
                .maintained()
                .contributions[0]
                .diagnostics
                .last_release_at,
            Some(f.at(5))
        );
    });
}

#[test]
fn gnome_retries_a_full_queue_during_continuous_bus_traffic() {
    use crate::sources::desktop::gnome::worker_tests::measure_during_bus_traffic;
    let start = Instant::now();
    let (sender, receiver) = native::RunnerSender::channel();
    for i in 0..native::QUEUE_SIZE {
        sender
            .send(RunnerMessage::Diagnostic(format!("busy {i}")))
            .unwrap();
    }
    let full = sender.observe_space_wait();
    measure_during_bus_traffic(start, Arc::new(sender), || {
        assert_eq!(full.try_recv(), Ok(()));
        for _ in 0..native::QUEUE_SIZE {
            assert!(matches!(
                receiver.try_recv(),
                Some(RunnerMessage::Diagnostic(_))
            ));
        }
    });
    let Some(RunnerMessage::Update(sample)) = receiver.try_recv() else {
        panic!("missing measurement");
    };
    assert_eq!(sample.observed_at, start + Duration::from_secs(5));
    assert_eq!(
        sample.activity,
        Some(ActivityObservation::Available {
            state: ActivityState::LastActiveAt(start + Duration::from_secs(4)),
            mode: ObservationMode::PushWithPull,
        })
    );
    assert!(receiver.try_recv().is_none());
}

#[test]
fn gnome_reconciles_inhibition_while_a_measurement_waits_for_space() {
    use crate::session::activity::Activity;
    use crate::sources::desktop::gnome::worker_tests::with_runner_queue;
    let mut f = Fixture::with_sources(ScreenBackend::Gnome, &[SourceId::Gnome]);
    with_runner_queue(f.start, f.updates.clone(), |session, handles| {
        let pull = handles.pull.clone().unwrap();
        f.runner.activity = Activity::new([(SourceId::Gnome, handles)]);
        f.flush(0);
        let (request, done) = PullRequest::new(Arc::default());
        pull.query(request);
        for i in 0..native::QUEUE_SIZE {
            f.runner
                .sender
                .send(RunnerMessage::Diagnostic(format!("busy {i}")))
                .unwrap();
        }
        let observed = f.runner.sender.observe_space_wait();
        session.reply_to_saturated_query();
        observed.recv_timeout(Duration::from_secs(5)).unwrap();
        // Keep all slots full while SessionManager answers. The shared
        // worker must process its answer without completing the idle query.
        session.refresh_while_saturated();
        assert_eq!(done.try_recv(), Err(mpsc::TryRecvError::Empty));
        f.flush(6);
        assert_eq!(
            done.recv_timeout(Duration::from_secs(5)).unwrap(),
            PullOutcome::Updated
        );
        f.flush(6);
        // GetIdletime reported one second idle at t=5, before the refresh.
        assert_eq!(
            f.runner.activity.evaluate(f.at(6)).latest_activity,
            Some(f.at(4))
        );
        let release = session.release_inhibitor();
        assert_eq!(
            release.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::LastActiveAt(f.at(4)),
                mode: ObservationMode::Push
            })
        );
    });
}

#[test]
fn cancel_during_queue_wait_discards_clear_before_inhibition_reconciliation() {
    let mut f = Fixture::with_sources(
        ScreenBackend::Auto,
        &[SourceId::Gnome, SourceId::Wayland, SourceId::KWin],
    );
    // Restore while locked so the trailing provider wake cannot reset idle time.
    f.runner
        .sender
        .send(RunnerMessage::SessionEvent {
            event: SessionEvent::Lock,
            source: EventSource::LinuxLogind,
            observed_at: f.start,
        })
        .unwrap();
    f.flush(0);
    f.updates.send(input(SourceId::Wayland, f.at(1))).unwrap();
    f.flush(1);
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    f.flush(11);
    let first = f.probes[2].query.lock().unwrap().take().unwrap();
    let mut inhibited = AdapterUpdate::new(SourceId::KWin, f.at(11));
    inhibited.inhibition = Some(InhibitionStatus::Inhibited);
    first.publish(f.updates.as_ref(), inhibited).unwrap();
    first.complete(PullOutcome::Updated);
    f.flush(11);
    f.flush(12);
    let interrupted = f.probes[2].query.lock().unwrap().take().unwrap();

    let mut clear = AdapterUpdate::new(SourceId::KWin, f.at(12));
    clear.inhibition = Some(InhibitionStatus::Clear);
    cancel_while_publishing(&mut f, 12, interrupted, clear.clone());

    // Only the replacement check's Clear counts. Recovery after cancellation
    // must not start a new release delay.
    let fresh = f.probes[2].query.lock().unwrap().take().unwrap();
    fresh.publish(f.updates.as_ref(), clear).unwrap();
    fresh.complete(PullOutcome::Updated);
    f.flush(12);
    let verdict = f
        .runner
        .inhibition
        .as_ref()
        .unwrap()
        .completed_diagnostics()
        .unwrap();
    assert_eq!(verdict.release_not_before, None);
    assert!(verdict.can_blank);
    assert_eq!(f.dispatcher.executor.off.len(), 2);
}

#[test]
fn shared_gnome_worker_rearms_across_inhibition_changes_with_all_slots_full() {
    use crate::session::activity::{Activity, ActivityCapabilities};
    use crate::sources::desktop::gnome::{worker_tests::through_lock_grace, GnomeSource};
    let mut f = Fixture::new(ScreenBackend::Gnome);
    let source = GnomeSource::new(true, true);
    f.runner.activity = Activity::new([(
        SourceId::Gnome,
        ActivityCapabilities {
            push: source.push_activity(),
            pull: source.pull_activity(),
        },
    )]);
    f.runner.activity.set_idle_interval(TIMEOUT);
    let (started, blocked) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    f.dispatcher.executor.blocked = Some((started, wait));
    let sender = f.runner.sender.clone();
    let updates = f.updates.clone();
    let start = f.start;
    let (locked, queued) = mpsc::channel();
    let (drained, finish) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            let mut wakes = Vec::new();
            through_lock_grace(&source, start, |update| {
                let initial = update.activity.is_some()
                    && update.observed_at == start
                    && update.inhibition.is_none();
                if update.wake == Some(WakeEvent::IndependentInput) {
                    wakes.push(update.observed_at - start);
                }
                updates.send(update).unwrap();
                if wakes.len() == 3 {
                    resume.send(()).unwrap();
                    finish.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                if initial {
                    sender
                        .send(RunnerMessage::SessionEvent {
                            event: SessionEvent::Lock,
                            source: EventSource::LinuxLogind,
                            observed_at: start,
                        })
                        .unwrap();
                    locked.send(()).unwrap();
                    blocked.recv().unwrap();
                    for i in 0..native::QUEUE_SIZE {
                        sender
                            .send(RunnerMessage::Diagnostic(format!("slot {i}")))
                            .unwrap();
                    }
                }
            });

            assert_eq!(
                wakes,
                [
                    Duration::from_millis(40),
                    Duration::from_millis(1020),
                    Duration::from_millis(2650)
                ]
            );
        });
        queued.recv().unwrap();
        f.flush(3);
        drained.send(()).unwrap();
    });
    assert!(
        !f.dispatcher.executor.stalled,
        "worker blocked before rearming Mutter"
    );
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    let gate = f.runner.inhibition.as_ref().unwrap().maintained();
    assert!(gate.allowed);
    assert_eq!(
        gate.contributions[0].diagnostics.last_release_at,
        Some(start + Duration::from_millis(1030))
    );
    assert_eq!(
        f.runner.engine.time_until_action(f.at(3)),
        Some(Duration::from_millis(9650))
    );
}

#[test]
fn mutter_input_inside_lock_grace_while_is_inhibited_is_pending_does_not_restore() {
    use crate::sources::desktop::gnome::worker_tests::input_during_refresh;
    let mut f = Fixture::new(ScreenBackend::Gnome);
    let start = f.start;
    let mut wake_times = Vec::new();
    input_during_refresh(start, |update| {
        let at = update.observed_at;
        let initial =
            update.activity.is_some() && update.observed_at == start && update.inhibition.is_none();
        if update.wake == Some(WakeEvent::IndependentInput) {
            wake_times.push(at - start);
        }
        f.updates.send(update).unwrap();
        if initial {
            f.runner
                .sender
                .send(RunnerMessage::SessionEvent {
                    event: SessionEvent::Lock,
                    source: EventSource::LinuxLogind,
                    observed_at: start,
                })
                .unwrap();
        }
        f.runner
            .process_ready(&mut io::sink(), &mut f.dispatcher, || at)
            .unwrap();
        if wake_times.len() < 2 {
            assert!(f.dispatcher.executor.on.is_empty());
            assert!(f.runner.engine.timed_power_off_pending());
        }
    });
    assert_eq!(
        wake_times,
        [Duration::from_millis(800), Duration::from_millis(1300)]
    );
    let gate = f.runner.inhibition.as_ref().unwrap().maintained();
    assert_eq!(
        gate.contributions[0].diagnostics.last_release_at,
        Some(start + Duration::from_millis(1200))
    );
    assert_eq!(f.dispatcher.executor.on.len(), 1);
    assert!(!f.runner.engine.timed_power_off_pending());
}

#[test]
fn reconnect_reconciles_inhibition_at_the_idle_deadline_while_mutter_is_pending() {
    use crate::sources::desktop::gnome::worker_tests::reconnect_with_pending_watch;
    let mut f = Fixture::with_sources(ScreenBackend::Auto, &[SourceId::Gnome, SourceId::Wayland]);
    let mut checked = false;
    let mut disconnected = false;
    reconnect_with_pending_watch(f.start, |update| {
        let at = update.observed_at;
        let lost = matches!(update.inhibition, Some(InhibitionStatus::Unavailable(_)));
        let reconciled = disconnected && update.inhibition == Some(InhibitionStatus::Inhibited);
        f.updates.send(update).unwrap();
        f.runner
            .process_ready(&mut io::sink(), &mut f.dispatcher, || at)
            .unwrap();
        if lost {
            disconnected = true;
            assert!(!f.runner.inhibition.as_ref().unwrap().blocks_blanking());
        }
        if reconciled {
            // Wayland still permits an automatic blanking attempt.
            assert!(f.runner.activity.evaluate(f.at(10)).native_available);
            f.flush(10);
            let gate = f.runner.inhibition.as_ref().unwrap();
            let verdict = gate.diagnostics().expect("checked the idle deadline");
            assert_eq!(verdict.evaluated_at, f.at(10));
            assert!(!verdict.can_blank);
            assert!(gate.blocks_blanking());
            checked = true;
        }
    });
    assert!(checked);
    assert!(f.dispatcher.executor.off.is_empty());
}

#[test]
fn gnome_only_resumes_blanking_before_session_manager_answers_on_reconnect() {
    use crate::sources::desktop::gnome::worker_tests::reconnect_with_pending_inhibition;
    let mut f = Fixture::with_sources(ScreenBackend::Gnome, &[SourceId::Gnome]);
    let mut config = honoring_config();
    config.screen_honor_idle_inhibitors = crate::config::ScreenHonorIdleInhibitorsPolicy::Disabled;
    f.runner
        .inhibition
        .as_mut()
        .unwrap()
        .configure(&config, TIMEOUT);
    let mut lost = false;
    reconnect_with_pending_inhibition(f.start, |update| {
        let at = update.observed_at;
        let measured = lost
            && matches!(
                update.activity,
                Some(ActivityObservation::Available {
                    state: ActivityState::LastActiveAt(_),
                    ..
                })
            );
        lost |= matches!(update.activity, Some(ActivityObservation::Unavailable(_)));
        if measured {
            let request = f.probes[0]
                .query
                .lock()
                .unwrap()
                .take()
                .expect("measurement requested after reconnect");
            request.publish(f.updates.as_ref(), update).unwrap();
            request.complete(PullOutcome::Updated);
        } else {
            f.updates.send(update).unwrap();
        }
        f.runner
            .process_ready(&mut io::sink(), &mut f.dispatcher, || at)
            .unwrap();
        if measured {
            assert!(f.runner.activity.evaluate(at).native_available);
            assert!(f.dispatcher.executor.off.is_empty());
            f.flush(10);
            assert_eq!(f.dispatcher.executor.off.len(), 1);
        }
    });
    assert_eq!(f.dispatcher.executor.off.len(), 1);
    assert!(!f.runner.inhibition.as_ref().unwrap().maintained().allowed);
}

mod gnome;
