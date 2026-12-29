//! Drive the native runner and GNOME worker through their normal channels.
//! Tests supply bus events, time and TV responses. The engine schedules queries.
use super::*;
use crate::inhibition::InhibitionStatus::{Absent, Clear, Inhibited, Unavailable};
use crate::sources::desktop::gnome::worker_tests::runtime::{
    source, Driver, Event, Event::*, IDLE_WATCH,
};

const POWER_OFF: Duration = Duration::from_secs(5);

struct Runtime {
    // Drop the control channel before joining the worker.
    bus: Driver,
    runner: NativeRunner,
    gamepad: UpdateSender,
    gamepad_probe: Arc<Probe>,
    tv: SessionEventDispatcher<Screen>,
    start: Instant,
    clock: Arc<Mutex<Instant>>,
}

impl Runtime {
    fn new(manager: Option<bool>) -> Self {
        Self::with_timeout(manager, TIMEOUT)
    }

    fn with_timeout(manager: Option<bool>, timeout: Duration) -> Self {
        let mut config = honoring_config();
        config.screen_honor_idle_inhibitors =
            crate::config::ScreenHonorIdleInhibitorsPolicy::Disabled;
        Self::with_config(manager, timeout, &config)
    }

    fn with_config(manager: Option<bool>, timeout: Duration, config: &Config) -> Self {
        let start = Instant::now();
        let clock = Arc::new(Mutex::new(start));
        let (gnome, mut bus) = source(start, manager);
        let (ready, rx) = mpsc::channel();
        let gamepad_probe = Arc::new(Probe::default());
        let gamepad = FakeSource(SourceId::Gamepad, gamepad_probe.clone(), ready);
        let runner = NativeRunner::start(
            ScreenBackend::Gnome,
            Some(config),
            InactivityEngine::new_with_power_off_after(timeout, POWER_OFF, start),
            vec![gnome, Box::new(gamepad)],
        );
        let tv = SessionEventDispatcher::new(Screen {
            clock: Some(clock.clone()),
            ..Default::default()
        });
        let gamepad = rx.recv().unwrap();
        bus.wait();
        let mut runtime = Self {
            bus,
            runner,
            gamepad,
            gamepad_probe,
            tv,
            start,
            clock,
        };
        runtime.flush(0);
        assert_eq!(runtime.bus.calls.idle, [timeout.as_millis() as u64]);
        assert_eq!(runtime.bus.calls.arms, [start]);
        runtime
    }

    fn at(&self, ms: u64) -> Instant {
        self.start + Duration::from_millis(ms)
    }

    fn flush(&mut self, ms: u64) {
        *self.clock.lock().unwrap() = self.at(ms);
        self.runner
            .process_ready(&mut io::sink(), &mut self.tv, || {
                *self.clock.lock().unwrap()
            })
            .unwrap();
    }

    fn send(&mut self, ms: u64, event: Event) {
        self.bus.step(self.at(ms), event);
        self.flush(ms);
    }

    fn status(&self) -> InhibitionStatus {
        self.runner
            .inhibition
            .as_ref()
            .unwrap()
            .maintained()
            .contributions[0]
            .diagnostics
            .status
            .clone()
    }

    fn reading(&self) -> ActivityState {
        match self.runner.activity.reading(SourceId::Gnome).unwrap() {
            ActivityObservation::Available { state, .. } => *state,
            other => panic!("missing GNOME reading: {other:?}"),
        }
    }

    fn dpms(&self, ms: u64) {
        self.runner
            .sender
            .send(RunnerMessage::SystemBlank {
                source: EventSource::LinuxDpms,
                observed_at: self.at(ms),
            })
            .unwrap();
    }

    fn reach_query(&mut self, ms: u64) {
        self.flush(ms - 1);
        assert!(!self.runner.engine.activity_requests().query_pending);
        self.flush(ms);
        assert!(self.runner.engine.activity_requests().query_pending);
    }

    fn query(&mut self, ms: u64) {
        let reads = self.bus.calls.reads.len();
        self.reach_query(ms);
        self.send(ms, Tick);
        assert_eq!(self.bus.calls.reads.len(), reads + 1);
        assert_eq!(self.bus.calls.reads[reads], self.at(ms));
    }

    fn blank_once(&mut self, ms: u64) {
        self.flush(ms - 1);
        assert!(self.tv.executor.off.is_empty());
        self.flush(ms);
        assert_eq!(self.tv.executor.off.len(), 1);
        self.flush(ms + 1);
        assert_eq!(
            self.tv.executor.off,
            [RuntimeEvent::from_session_event(
                EventSource::DesktopSession,
                SessionEvent::Idle
            )]
        );
    }
}

#[test]
fn burst_uses_one_input_watch_until_idle_and_blanks_once() {
    let mut r = Runtime::new(Some(false));
    for n in 0..=150 {
        r.send(n * 100, Input);
        assert!(r.tv.executor.off.is_empty());
    }
    assert_eq!(r.bus.calls.arms, [r.start]);
    assert_eq!(r.reading(), ActivityState::Active);
    r.flush(24_999);
    assert!(r.tv.executor.off.is_empty());
    r.send(25_000, Idle);
    assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(15_000)));
    assert_eq!(r.bus.calls.arms, [r.start, r.at(25_000)]);
    assert_eq!(r.bus.calls.idle, [10_000]);
    assert!(r.bus.calls.reads.is_empty());
    r.flush(26_000);
    assert_eq!(r.tv.executor.off.len(), 1);
    assert!(r.tv.executor.on.is_empty());
}

#[test]
fn release_before_first_measurement_keeps_the_input_deadline() {
    let mut r = Runtime::with_timeout(Some(true), Duration::from_secs(2));
    r.send(100, Input);
    r.send(650, Manager(Some(false)));
    assert_eq!(r.status(), Clear);
    assert!(!r.runner.activity.evaluate(r.at(650)).needs_pull);
    assert_eq!(r.bus.calls.refreshes, 2);
    assert_eq!(
        r.runner.engine.time_until_action(r.at(650)),
        Some(Duration::from_millis(1_450))
    );
    assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(100)));
    r.blank_once(2_100);
    // Mutter fires its idle watch one interval after release.
    r.send(2_650, Idle);
    assert_eq!(r.tv.executor.off.len(), 1);
    assert!(r.bus.calls.reads.is_empty());
}

#[test]
fn input_after_measurement_survives_either_delivery_order_with_release() {
    for input_first in [true, false] {
        let mut r = Runtime::new(Some(true));
        r.query(5_000);
        r.send(5_000, Measurement(Some(5_000)));
        assert_eq!(r.reading(), ActivityState::LastActiveAt(r.start));
        // The worker observes both events before the runner drains either.
        let release = Manager(Some(false));
        let (first, second) = if input_first {
            (Input, release)
        } else {
            (release, Input)
        };
        let input_ms = if input_first { 5_500 } else { 6_000 };
        r.bus.step(r.at(5_500), first);
        r.send(6_000, second);
        assert_eq!(r.status(), Clear);
        r.flush(10_000);
        if input_first {
            assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(input_ms)));
            r.blank_once(input_ms + 10_000);
        } else {
            assert_eq!(r.reading(), ActivityState::Active);
            r.flush(input_ms + 9_999);
            assert!(r.tv.executor.off.is_empty());
            r.send(input_ms + 10_000, Idle);
            assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(input_ms)));
        }
        assert_eq!(r.tv.executor.off.len(), 1);
        assert_eq!(r.bus.calls.reads, [r.at(5_000)]);
    }
}

fn release_and_reset_replies() -> [[Event; 2]; 2] {
    [
        [ConfirmRelease, Measurement(Some(0))],
        [Measurement(Some(0)), ConfirmRelease],
    ]
}

#[test]
fn release_during_rearm_discards_the_reset_counter_and_blanks_at_300_seconds() {
    for replies in release_and_reset_replies() {
        let mut r = Runtime::with_timeout(Some(true), Duration::from_secs(300));
        r.send(0, Input);
        r.reach_query(150_000);
        r.send(150_000, HoldRearm);
        assert_eq!(r.bus.calls.arms, [r.start, r.at(150_000)]);
        assert!(r.bus.calls.reads.is_empty());
        let refreshes = r.bus.calls.refreshes;
        r.send(150_000, BeginRelease);
        assert_eq!(r.bus.calls.refreshes, refreshes + 1);
        assert_eq!(r.status(), Inhibited);
        assert!(r.bus.calls.reads.is_empty());
        r.send(150_000, Rearmed(2));
        assert_eq!(r.bus.calls.reads, [r.at(150_000)]);
        let mut cleared = false;
        for event in replies {
            cleared |= matches!(event, ConfirmRelease);
            r.send(150_000, event);
            if cleared {
                assert_eq!(r.status(), Clear);
                assert_eq!(
                    r.runner.engine.time_until_action(r.at(150_000)),
                    Some(Duration::from_secs(150))
                );
                assert_eq!(r.reading(), ActivityState::LastActiveAt(r.start));
            } else {
                assert_eq!(r.status(), Inhibited);
                assert_eq!(r.reading(), ActivityState::Active);
            }
        }
        assert!(!r.runner.engine.activity_requests().query_pending);
        r.blank_once(300_000);
        assert_eq!(r.bus.calls.reads.len(), 1);
    }
}

#[test]
fn release_during_measurement_preserves_the_300_second_deadline_without_idle() {
    for replies in release_and_reset_replies() {
        let mut r = Runtime::with_timeout(Some(true), Duration::from_secs(300));
        // Gamepad input supplies a timestamp without marking Mutter continuously active.
        r.gamepad.send(gamepad_input(r.start)).unwrap();
        r.flush(0);
        r.query(150_000);
        r.send(150_000, BeginRelease);
        assert_eq!(r.status(), Inhibited);
        for event in replies {
            r.send(150_000, event);
        }
        assert_eq!(r.status(), Clear);
        let now = r.at(150_000);
        assert_eq!(
            r.runner.activity.evaluate(now).latest_activity,
            Some(r.start)
        );
        assert_eq!(
            r.runner.engine.time_until_action(now),
            Some(Duration::from_secs(150))
        );
        r.blank_once(300_000);
    }
}

#[test]
fn clear_recovery_before_first_measurement_keeps_input_after_manager_loss() {
    let mut r = Runtime::with_config(Some(true), Duration::from_secs(2), &honoring_config());
    assert_eq!(r.status(), Inhibited);
    r.send(100, Manager(None));
    assert!(matches!(r.status(), Unavailable(_)));
    r.send(270, Input);
    assert!(r.runner.activity.evaluate(r.at(270)).needs_pull);
    r.send(725, Manager(Some(false)));
    assert_eq!(r.status(), Clear);
    assert_eq!(r.bus.calls.refreshes, 2);
    assert!(!r.runner.activity.evaluate(r.at(725)).needs_pull);
    assert_eq!(
        r.runner.engine.time_until_action(r.at(725)),
        Some(Duration::from_millis(1_545))
    );
    assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(270)));
    r.blank_once(2_270);
    assert!(r.bus.calls.reads.is_empty());
}

#[test]
fn loss_while_inhibited_keeps_sampling_after_input_until_the_quiet_deadline() {
    let mut r = Runtime::new(Some(true));
    assert_eq!(r.status(), Inhibited);
    r.send(1_000, Manager(None));
    assert!(matches!(r.status(), Unavailable(_)));
    r.send(2_000, Input);
    assert_eq!(r.reading(), ActivityState::Active);
    for ms in [7_000, 9_500, 10_750, 11_750] {
        r.query(ms);
        r.send(ms, Measurement(Some(ms - 2_000)));
        assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(2_000)));
    }
    assert_eq!(r.bus.calls.arms, [r.start, r.at(7_000)]);
    r.blank_once(12_000);
    r.send(12_100, Manager(Some(false)));
    assert_eq!(r.status(), Clear);
    assert!(!r.runner.activity.evaluate(r.at(12_100)).needs_pull);
    assert!(r.tv.executor.on.is_empty());
}

#[test]
fn absent_or_previously_clear_manager_needs_no_measurement_until_inhibited_recovery() {
    for initial in [None, Some(false)] {
        let mut r = Runtime::new(initial);
        if initial.is_some() {
            assert_eq!(r.status(), Clear);
            r.send(1_000, Manager(None));
            assert!(matches!(r.status(), Unavailable(_)));
        } else {
            assert_eq!(r.status(), Absent);
        }
        r.flush(5_000);
        r.send(5_000, Tick);
        assert!(r.bus.calls.reads.is_empty());
        assert!(!r.runner.activity.evaluate(r.at(5_000)).needs_pull);
        r.send(6_000, Manager(Some(true)));
        assert_eq!(r.status(), Inhibited);
        r.send(6_000, Tick);
        assert_eq!(r.bus.calls.reads, [r.at(6_000)]);
        r.send(6_000, Measurement(Some(6_000)));
        r.send(7_000, Manager(Some(false)));
        r.blank_once(10_000);
    }
}

#[test]
fn lock_grace_uses_input_receipt_time_while_the_tv_blocks() {
    for qualifying_input in [false, true] {
        let mut r = Runtime::new(Some(false));
        let (started, blocked) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        r.tv.executor.blocked = Some((started, wait));
        r.runner
            .sender
            .send(RunnerMessage::SessionEvent {
                event: SessionEvent::Lock,
                source: EventSource::LinuxLogind,
                observed_at: r.start,
            })
            .unwrap();
        let start = r.start;
        let clock = r.clock.clone();
        let probe = r.gamepad_probe.clone();
        let bus = &mut r.bus;
        thread::scope(|scope| {
            scope.spawn(move || {
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(
                    *probe.watch.lock().unwrap(),
                    Some(start + Duration::from_secs(1))
                );
                bus.step(start + Duration::from_millis(500), Input);
                assert_eq!(bus.calls.arms, [start]);
                bus.step(start + Duration::from_millis(900), ProviderWake);
                bus.step(start + Duration::from_secs(1), Tick);
                assert_eq!(bus.calls.arms, [start, start + Duration::from_secs(1)]);
                bus.step(start + Duration::from_millis(1_050), ProviderWake);
                if qualifying_input {
                    bus.step(start + Duration::from_millis(1_100), Input);
                }
                *clock.lock().unwrap() = start + Duration::from_millis(1_500);
                resume.send(()).unwrap();
            });
            r.runner
                .process_ready(&mut io::sink(), &mut r.tv, || *r.clock.lock().unwrap())
                .unwrap();
        });
        assert!(!r.tv.executor.stalled);
        assert_eq!(
            r.tv.executor.off,
            [RuntimeEvent::from_session_event(
                EventSource::LinuxLogind,
                SessionEvent::Lock
            )]
        );
        assert_eq!(r.tv.executor.on.len(), usize::from(qualifying_input));
        assert_eq!(r.runner.engine.timed_power_off_pending(), !qualifying_input);
        let expected_watch = (!qualifying_input).then(|| r.at(1_000));
        assert_eq!(
            r.runner.engine.activity_requests().watch_input_from,
            expected_watch
        );
        assert_eq!(*r.gamepad_probe.watch.lock().unwrap(), expected_watch);
        if qualifying_input {
            assert_eq!(
                r.tv.executor.on[0],
                RuntimeEvent::from_session_event(
                    EventSource::DesktopSession,
                    SessionEvent::UserActivity
                )
            );
            assert_eq!(
                r.runner.engine.time_until_action(r.at(1_500)),
                Some(Duration::from_millis(9_600))
            );
        }
        r.flush(6_499);
        assert!(r.tv.executor.power_off.is_empty());
        r.flush(6_500);
        assert_eq!(
            r.tv.executor.power_off.len(),
            usize::from(!qualifying_input)
        );
    }
}

#[test]
fn delayed_dpms_and_mutter_input_preserve_restore_and_power_off_order() {
    let mut r = Runtime::new(Some(false));
    // Deliver the older input after DPMS. A second blank cannot restart the timer.
    r.dpms(3_000);
    r.bus.step(r.at(2_000), Input);
    r.flush(4_000);
    r.dpms(4_500);
    r.flush(5_000);
    assert_eq!(r.tv.executor.off.len(), 1);
    assert_eq!(r.tv.executor.off[0].source, EventSource::LinuxDpms);
    assert!(r.tv.executor.on.is_empty());
    r.flush(8_999);
    assert!(r.tv.executor.power_off.is_empty());
    r.flush(9_000);
    r.flush(10_000);
    assert_eq!(r.tv.executor.power_off.len(), 1);

    let mut r = Runtime::new(Some(false));
    // Deliver an older DPMS observation after new input, then a fresh blank.
    r.send(4_000, Input);
    r.dpms(3_000);
    r.flush(5_000);
    assert!(r.tv.executor.off.is_empty());
    r.dpms(6_000);
    r.flush(6_000);
    r.send(6_000, Tick);
    assert_eq!(r.bus.calls.arms, [r.start, r.at(6_000)]);
    r.send(6_100, Input);
    assert_eq!(r.tv.executor.on.len(), 1);
    r.send(6_200, ProviderWake);
    r.flush(11_000);
    assert_eq!(r.tv.executor.off.len(), 1);
    assert_eq!(r.tv.executor.on.len(), 1);
    assert!(r.tv.executor.power_off.is_empty());
}

#[test]
fn gamepad_input_outlives_an_older_mutter_measurement_and_release() {
    let mut r = Runtime::new(Some(true));
    r.query(5_000);
    r.gamepad.send(gamepad_input(r.at(5_100))).unwrap();
    r.flush(5_100);
    r.send(5_200, Measurement(Some(4_200)));
    assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(1_000)));
    r.send(6_000, Manager(Some(false)));
    assert_eq!(
        r.runner.activity.evaluate(r.at(6_000)).latest_activity,
        Some(r.at(5_100))
    );
    r.flush(11_000);
    r.blank_once(15_100);
}

#[test]
fn measurement_failures_only_withdraw_the_gnome_reading_and_success_resets_the_count() {
    for consecutive in [true, false] {
        let mut r = Runtime::new(Some(true));
        r.query(5_000);
        r.send(5_000, Measurement(Some(1_000)));
        let first = ActivityState::LastActiveAt(r.at(4_000));
        assert_eq!(r.reading(), first);
        r.gamepad.send(gamepad_input(r.at(6_000))).unwrap();
        r.flush(6_000);

        r.query(11_000);
        r.send(11_000, Measurement(None));
        assert_eq!(r.reading(), first);

        r.query(13_500);
        if consecutive {
            r.send(13_500, Measurement(None));
            assert_eq!(r.reading(), ActivityState::Unknown);
            let activity = r.runner.activity.evaluate(r.at(13_500));
            assert_eq!(activity.latest_activity, Some(r.at(6_000)));
            assert!(activity.native_available && activity.needs_pull);
            assert_eq!(r.status(), Inhibited);
            r.query(14_750);
            r.send(14_750, Measurement(Some(750)));
            assert_eq!(r.reading(), ActivityState::LastActiveAt(r.at(14_000)));
        } else {
            r.send(13_500, Measurement(Some(500)));
            let recovered = ActivityState::LastActiveAt(r.at(13_000));
            assert_eq!(r.reading(), recovered);
            r.query(18_250);
            r.send(18_250, Measurement(None));
            assert_eq!(r.reading(), recovered);
        }
        assert!(r.tv.executor.off.is_empty());
    }
}

#[test]
fn invalid_rearm_suspends_blanking_until_the_worker_retries() {
    let mut r = Runtime::new(Some(true));
    r.send(0, Input);
    r.reach_query(5_000);
    r.send(5_000, HoldRearm);
    r.send(5_000, Rearmed(0));
    assert_eq!(r.bus.calls.removed, [IDLE_WATCH]);
    assert!(r.bus.calls.reads.is_empty());
    assert_eq!(r.status(), Inhibited);
    assert!(!r.runner.activity.evaluate(r.at(5_000)).native_available);
    assert_eq!(r.runner.engine.time_until_action(r.at(5_000)), None);
    r.send(6_999, Tick);
    assert_eq!(r.bus.calls.idle.len(), 1);
    r.send(7_000, Tick);
    assert_eq!(r.bus.calls.idle.len(), 2);
    assert!(r.runner.activity.evaluate(r.at(7_000)).native_available);
    r.send(7_100, Input);
    assert_eq!(r.reading(), ActivityState::Active);
}

#[test]
fn reconnect_reconciles_manager_and_only_the_replacement_owners_input_restores() {
    let mut r = Runtime::new(Some(true));
    r.dpms(1_000);
    r.flush(1_000);
    r.send(1_500, Disconnect);
    assert!(r.bus.calls.retry);
    assert!(matches!(r.status(), Unavailable(_)));
    assert!(!r.runner.activity.evaluate(r.at(1_500)).native_available);
    r.send(3_500, Reconnect(false));
    assert_eq!(r.bus.calls.refreshes, 2);
    assert_eq!(r.bus.calls.idle, [10_000, 10_000]);
    assert_eq!(r.status(), Clear);
    assert!(!r.runner.activity.evaluate(r.at(3_500)).needs_pull);
    assert_eq!(
        r.runner
            .inhibition
            .as_ref()
            .unwrap()
            .maintained()
            .contributions[0]
            .diagnostics
            .last_release_at,
        None
    );
    r.send(3_600, OldInput);
    assert!(r.tv.executor.on.is_empty());
    r.send(3_700, Input);
    assert_eq!(r.tv.executor.on.len(), 1);
    assert_eq!(r.reading(), ActivityState::Active);
    r.flush(6_000);
    assert!(r.tv.executor.power_off.is_empty());
}
