use super::*;
use crate::session::activity::{ActivityCapabilities, PullActivity, PushActivity};
use crate::sources::desktop::{PullOutcome, PullRequest, UpdateSender};
use std::sync::Arc;
const IDLE: u32 = 70;
const INTERVAL: Duration = Duration::from_secs(10);
use crate::inhibition::InhibitionStatus::{self, Absent, Clear, Inhibited, Unavailable};
use crate::inhibition::{Inhibition, InhibitionCapabilities};
use crate::session::activity::{ActivityObservation, ActivityState, ObservationMode, WakeEvent};
use crate::session_bus::{
    BusCall, BusEvent, BusReply, DbusSessionBusClient, PendingCall, PrivateDbusDaemon,
};
use crate::sources::desktop::{AdapterUpdate, SourceAdapter, SourceId};
use dbus::{blocking::Connection, Message};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{atomic::AtomicU64, mpsc};
use std::time::Instant;

const MANAGER: &str = "org.gnome.SessionManager";
const MUTTER: &str = ":1.10";
const SAVER: &str = ":1.11";
const SESSION: &str = ":1.12";

enum Step {
    Signal(BusSignal),
    NextInput(u32),
    NextOwnerChange(u32),
    Quiet,
    Disconnect,
}

fn owner(name: &str, old: &str, new: &str) -> Step {
    Step::Signal(
        BusSignal::new(DBUS_OBJECT_PATH, DBUS_INTERFACE, "NameOwnerChanged")
            .with_sender(DBUS_SERVICE_NAME)
            .with_body([name, old, new].map(|s| BusValue::String(s.into())).into()),
    )
}

fn input(sender: &str, id: u32) -> Step {
    Step::Signal(
        BusSignal::new(
            GNOME_IDLE_MONITOR_PATH,
            GNOME_IDLE_MONITOR_INTERFACE,
            "WatchFired",
        )
        .with_sender(sender)
        .with_body(vec![BusValue::U32(id)]),
    )
}

fn provider(sender: &str, member: &str) -> Step {
    let mut signal = BusSignal::new(
        GNOME_SCREEN_SAVER_PATH,
        GNOME_SCREEN_SAVER_INTERFACE,
        member,
    )
    .with_sender(sender);
    if member == "ActiveChanged" {
        signal = signal.with_body(vec![BusValue::Bool(false)]);
    }
    Step::Signal(signal)
}

fn change(sender: &str, member: &str) -> Step {
    Step::Signal(
        BusSignal::new("/org/gnome/SessionManager", MANAGER, member)
            .with_sender(sender)
            .with_body(vec![BusValue::ObjectPath("/inhibitor/1".into())]),
    )
}

struct Script {
    defer: Option<&'static str>,
    pending: Option<(PendingCall, Instant)>,
    timed_out: bool,
    lookup_delay: Duration,
    expected_arms: VecDeque<Instant>,
    disconnected: bool,
    step_duration: Duration,
    mutter: Option<String>,
    manager: Option<String>,
    readings: VecDeque<bool>,
    idle_ms: Option<u64>,
    events: VecDeque<Step>,
}

fn script(readings: &[bool], events: impl IntoIterator<Item = Step>) -> Script {
    Script {
        defer: None,
        pending: None,
        timed_out: false,
        lookup_delay: Duration::ZERO,
        expected_arms: VecDeque::new(),
        disconnected: false,
        step_duration: Duration::from_millis(10),
        mutter: Some(MUTTER.into()),
        manager: (!readings.is_empty()).then(|| SESSION.into()),
        idle_ms: None,
        readings: readings.iter().copied().collect(),
        events: events.into_iter().collect(),
    }
}

struct Bus<'a> {
    script: Script,
    clock: &'a Cell<Instant>,
    stop: &'a AtomicBool,
    next_watch: u32,
    activity: bool,
    matches: Vec<String>,
}

impl SessionBusClient for Bus<'_> {
    fn is_connected(&self) -> bool {
        !self.script.disconnected
    }

    fn name_has_owner(&mut self, name: &str) -> Result<bool, SessionBusError> {
        if name == MANAGER {
            assert!(self.matches.iter().any(|m| m == "InhibitorAdded"));
            return Ok(self.script.manager.is_some());
        }
        assert!(self.activity, "inhibition-only worker touched {name}");
        Ok(match name {
            GNOME_SHELL_NAME | GNOME_SCREEN_SAVER_NAME => true,
            GNOME_IDLE_MONITOR_NAME => self.script.mutter.is_some(),
            _ => panic!("unexpected service {name}"),
        })
    }

    fn add_signal_match(&mut self, rule: BusSignalMatch<'_>) -> Result<(), SessionBusError> {
        if !self.activity {
            assert!(matches!(rule.interface, Some(DBUS_INTERFACE | MANAGER)));
        }
        self.matches.push(rule.member.unwrap_or("*").into());
        Ok(())
    }

    fn call_method(&mut self, call: BusMethodCall<'_>) -> Result<BusReply, SessionBusError> {
        let value = match call.member {
            "GetNameOwner" => {
                let [BusValue::String(name)] = call.body.as_slice() else {
                    panic!()
                };
                let owner = match name.as_str() {
                    GNOME_IDLE_MONITOR_NAME => self.script.mutter.as_deref().unwrap(),
                    GNOME_SCREEN_SAVER_NAME => SAVER,
                    MANAGER => {
                        self.clock.set(self.clock.get() + self.script.lookup_delay);
                        self.script.manager.as_deref().unwrap()
                    }
                    _ => panic!("unexpected owner lookup {name}"),
                };
                BusValue::String(owner.to_owned())
            }
            "AddIdleWatch" => {
                assert_eq!(Some(call.destination), self.script.mutter.as_deref());
                assert_eq!(call.body, [BusValue::U64(10000)]);
                BusValue::U32(IDLE)
            }
            "RemoveWatch" => return Ok(BusReply::new(vec![])),
            "AddUserActiveWatch" => {
                assert!(self.activity);
                assert!(self.matches.iter().any(|m| m == "WatchFired"));
                assert_eq!(Some(call.destination), self.script.mutter.as_deref());
                if let Some(expected) = self.script.expected_arms.pop_front() {
                    assert_eq!(
                        self.clock.get(),
                        expected,
                        "arm only at the requested threshold"
                    );
                }
                self.next_watch += 1;
                BusValue::U32(self.next_watch)
            }
            "GetIdletime" => {
                BusValue::U64(self.script.idle_ms.take().expect("unexpected measurement"))
            }
            "IsInhibited" => {
                assert_eq!(Some(call.destination), self.script.manager.as_deref());
                assert_eq!(call.body, [BusValue::U32(8)]);
                BusValue::Bool(
                    self.script
                        .readings
                        .pop_front()
                        .expect("unexpected refresh"),
                )
            }
            member => panic!("unexpected call {member}"),
        };
        Ok(BusReply::new(vec![value]))
    }

    fn start_call(&mut self, call: BusMethodCall<'_>) -> Result<BusCall, SessionBusError> {
        if self.script.defer == Some(call.member) {
            self.script.defer = None;
            let deadline = self.clock.get() + Duration::from_millis(20);
            let pending = PendingCall::scripted(1, deadline);
            self.script.pending = Some((pending, deadline));
            return Ok(BusCall::Pending(pending));
        }
        self.call_method(call).map(BusCall::Ready)
    }

    fn next_event(
        &mut self,
        timeout: Duration,
        pending: &[Option<PendingCall>],
    ) -> Result<Option<BusEvent>, SessionBusError> {
        if let Some(signal) = self.process(timeout)? {
            return Ok(Some(BusEvent::Signal(signal)));
        }
        // Like libdbus, deliver buffered signals first. An expired call keeps
        // returning a timeout until its consumer stops passing it back.
        if let Some((call, deadline)) = self.script.pending {
            if self.clock.get() >= deadline && pending.contains(&Some(call)) {
                assert!(
                    !self.script.timed_out,
                    "worker requested the same expired call twice"
                );
                self.script.timed_out = true;
                return Ok(Some(BusEvent::Reply(
                    call,
                    Err(SessionBusError::ReplyTimeout(Duration::from_millis(20))),
                )));
            }
        }
        Ok(None)
    }

    fn process(&mut self, timeout: Duration) -> Result<Option<BusSignal>, SessionBusError> {
        // A nonblocking drain only sees events already in the queue.
        let step = match self.script.events.front() {
            Some(Step::NextInput(_) | Step::NextOwnerChange(_)) if timeout.is_zero() => {
                return Ok(None)
            }
            Some(Step::NextOwnerChange(id)) => {
                let delay = Duration::from_millis(10);
                self.clock.set(self.clock.get() + delay.min(timeout));
                if timeout < delay {
                    return Ok(None);
                }
                let signal = owner(&format!("org.example.Service{id}"), "", ":1.80");
                self.script.events.pop_front();
                Some(signal)
            }
            Some(Step::NextInput(id)) => {
                // A missing one-shot cannot deliver input during this wait.
                if *id != IDLE && *id > self.next_watch {
                    self.script.events.pop_front();
                    self.clock.set(self.clock.get() + timeout);
                    return Ok(None);
                }
                self.clock
                    .set(self.clock.get() + Duration::from_micros(500));
                let signal = input(MUTTER, *id);
                self.script.events.pop_front();
                Some(signal)
            }
            _ => {
                self.clock.set(self.clock.get() + self.script.step_duration);
                self.script.events.pop_front()
            }
        };
        match step {
            Some(Step::Signal(signal)) => {
                if signal.sender.as_deref() == Some(DBUS_SERVICE_NAME) {
                    if let Some(change) = parse_name_owner_changed_signal(&signal) {
                        match change.name.as_str() {
                            MANAGER => self.script.manager = change.new_owner,
                            GNOME_IDLE_MONITOR_NAME => self.script.mutter = change.new_owner,
                            _ => {}
                        }
                    }
                }
                Ok(Some(signal))
            }
            Some(Step::NextInput(_) | Step::NextOwnerChange(_)) => unreachable!(),
            Some(Step::Quiet) => Ok(None),
            Some(Step::Disconnect) => {
                self.script.disconnected = true;
                Err(SessionBusError::Transport("disconnected".into()))
            }
            None if self.script.disconnected => Ok(None),
            None => {
                assert!(self.script.defer.is_none(), "missed a deferred call");
                assert!(
                    self.script.expected_arms.is_empty(),
                    "missed an input registration"
                );
                assert!(self.script.readings.is_empty(), "missed a refresh");
                self.stop.store(true, Ordering::SeqCst);
                Ok(None)
            }
        }
    }
}

fn inhibition_gate(source: &GnomeSource) -> Inhibition {
    let config =
        crate::config::parse_config("tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\nscreen_honor_idle_inhibitors=enabled\n")
            .unwrap();
    Inhibition::from_capabilities(
        &config,
        Duration::from_secs(10),
        [(
            SourceId::Gnome,
            InhibitionCapabilities {
                push: source.push_inhibition(),
                pull: None,
            },
        )],
    )
}

struct History {
    events: Vec<AdapterUpdate>,
    last_release: Option<Instant>,
}

fn run(activity: bool, scripts: impl IntoIterator<Item = Script>) -> History {
    let source = GnomeSource::new(activity, true);
    let active = source.push_activity();
    if let Some(a) = &active {
        a.set_idle_interval(INTERVAL);
    }
    let manager = source.push_inhibition().unwrap();
    assert_eq!(active.is_some(), activity);
    let mut scripts = scripts.into_iter().collect::<VecDeque<_>>();
    let mut retries = scripts.len() - 1;
    let stop = AtomicBool::new(false);
    let clock = Cell::new(Instant::now());
    let mut seen = Vec::new();
    let mut gate = inhibition_gate(&source);
    let mut activity_ready = false;
    let mut manager_ready = false;
    source.run_with(
        &stop,
        || {
            Ok(Bus {
                script: scripts.pop_front().expect("unexpected reconnect"),
                clock: &clock,
                stop: &stop,
                next_watch: 0,
                activity,
                matches: vec![],
            })
        },
        |_| {
            retries = retries.checked_sub(1).expect("unexpected retry");
        },
        || clock.get(),
        None,
        |update| {
            assert_eq!(update.source, SourceId::Gnome);
            if let Some(status) = &update.activity {
                assert!(activity);
                activity_ready = matches!(status, ActivityObservation::Available { .. });
            }
            if let Some(status) = &update.inhibition {
                manager_ready = matches!(status, Clear | Inhibited);
            }
            assert_eq!(
                active.as_ref().is_some_and(|handle| handle.is_available()),
                activity_ready
            );
            assert_eq!(manager.is_available(), manager_ready);
            gate.apply(&update);
            seen.push(update);
        },
    );
    assert!(scripts.is_empty());
    assert_eq!(retries, 0);
    History {
        events: seen,
        last_release: gate.maintained().contributions[0]
            .diagnostics
            .last_release_at,
    }
}

fn measured(state: ActivityState) -> ActivityObservation {
    ActivityObservation::Available {
        state,
        mode: ObservationMode::PushWithPull,
    }
}

fn ready() -> ActivityObservation {
    ActivityObservation::Available {
        state: ActivityState::Unknown,
        mode: ObservationMode::Push,
    }
}

fn statuses(events: &[AdapterUpdate]) -> Vec<InhibitionStatus> {
    events.iter().filter_map(|u| u.inhibition.clone()).collect()
}

fn wakes(events: &[AdapterUpdate]) -> Vec<WakeEvent> {
    events.iter().filter_map(|u| u.wake).collect()
}

#[test]
fn initial_screen_saver_lookup_preserves_the_intermediate_owners_wake() {
    let history = run(
        true,
        [script(
            &[true],
            [
                owner(GNOME_SCREEN_SAVER_NAME, ":1.31", ":1.32"),
                provider(":1.32", "WakeUpScreen"),
                provider(SAVER, "ActiveChanged"),
                owner(GNOME_SCREEN_SAVER_NAME, ":1.32", SAVER),
                Step::Quiet,
            ],
        )],
    );
    assert_eq!(wakes(&history.events), [WakeEvent::WakeRequested]);
    assert_eq!(statuses(&history.events), [Inhibited]);
}

#[test]
fn refresh_rechecks_a_dirty_snapshot_and_routes_queued_input_and_provider_signals() {
    use Step::Quiet;
    let History {
        events,
        last_release,
    } = run(
        true,
        [script(
            &[true, false, true, false],
            [
                Quiet,
                change(SESSION, "InhibitorRemoved"),
                input(MUTTER, 1),
                change(SESSION, "InhibitorAdded"),
                provider(SAVER, "ActiveChanged"),
                Quiet,
                Quiet,
                input(MUTTER, IDLE),
                input(MUTTER, 2),
                provider(SAVER, "WakeUpScreen"),
                change(SESSION, "InhibitorRemoved"),
                Quiet,
            ],
        )],
    );
    assert_eq!(events[0].activity, Some(ready()));
    assert_eq!(events[0].inhibition, None);
    assert_eq!(events[1].activity, Some(measured(ActivityState::Unknown)));
    assert_eq!(events[1].inhibition, Some(Inhibited));
    assert_eq!(statuses(&events), [Inhibited, Inhibited, Clear]);
    assert_eq!(
        wakes(&events),
        [
            WakeEvent::IndependentInput,
            WakeEvent::ProviderActive,
            WakeEvent::IndependentInput,
            WakeEvent::WakeRequested
        ]
    );
    assert_eq!(
        events[2].observed_at - events[0].observed_at,
        Duration::from_millis(30)
    );
    assert_eq!(events.last().unwrap().inhibition, Some(Clear));
    assert_eq!(
        last_release,
        Some(events[0].observed_at + Duration::from_millis(110))
    );
}

#[test]
fn disconnect_during_refresh_reports_both_losses_then_reconnects_with_new_owners() {
    use Step::{Disconnect, Quiet};
    let first = script(
        &[true, false],
        [
            Quiet,
            change(SESSION, "InhibitorRemoved"),
            input(MUTTER, 1),
            Disconnect,
        ],
    );
    let mut second = script(
        &[false],
        [
            Quiet,
            input(MUTTER, 1),
            change(SESSION, "InhibitorAdded"),
            input(":1.20", 1),
        ],
    );
    second.mutter = Some(":1.20".into());
    second.manager = Some(":1.22".into());
    let History {
        events,
        last_release,
    } = run(true, [first, second]);
    assert_eq!(last_release, None);
    let [ready_before, initial, input, loss, ready_after, recovery, next_input] = events.as_slice()
    else {
        panic!("unexpected updates: {events:?}");
    };
    assert_eq!(ready_before.activity, Some(ready()));
    assert_eq!(initial.inhibition, Some(Inhibited));
    assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
    assert!(matches!(
        loss.activity,
        Some(ActivityObservation::Unavailable(_))
    ));
    assert!(matches!(loss.inhibition, Some(Unavailable(_))));
    assert_eq!(ready_after.activity, Some(measured(ActivityState::Unknown)));
    assert_eq!(recovery.inhibition, Some(Clear));
    assert_eq!(next_input.wake, Some(WakeEvent::IndependentInput));
    assert!(input.observed_at < next_input.observed_at);
}

#[test]
fn disconnecting_read_drains_buffered_input_before_the_shared_loss() {
    // The failed transport read leaves an earlier watch signal in libdbus.
    // The worker can still dequeue it without a live connection.
    let first = script(
        &[true, false],
        [
            Step::Quiet,
            change(SESSION, "InhibitorRemoved"),
            Step::Disconnect,
            input(MUTTER, 1),
        ],
    );
    let second = script(&[false], [Step::Quiet]);
    let History {
        events,
        last_release,
    } = run(true, [first, second]);
    let [ready_before, initial, input, loss, ready_after, recovery] = events.as_slice() else {
        panic!("unexpected updates: {events:?}");
    };
    assert_eq!(ready_before.activity, Some(ready()));
    assert_eq!(initial.inhibition, Some(Inhibited));
    assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
    assert!(matches!(
        loss.activity,
        Some(ActivityObservation::Unavailable(_))
    ));
    assert!(matches!(loss.inhibition, Some(Unavailable(_))));
    assert_eq!(ready_after.activity, Some(measured(ActivityState::Unknown)));
    assert_eq!(recovery.inhibition, Some(Clear));
    assert_eq!(last_release, None);
}

#[test]
fn queued_mutter_loss_during_disconnect_rejects_stale_input_before_reconnect() {
    // The failed transport read leaves owner loss, the old owner's firing
    // and a valid ScreenSaver wake queued in that order.
    let first = script(
        &[true],
        [
            Step::Quiet,
            Step::Disconnect,
            owner(GNOME_IDLE_MONITOR_NAME, MUTTER, ""),
            input(MUTTER, 1),
            input(MUTTER, IDLE),
            provider(SAVER, "WakeUpScreen"),
        ],
    );
    let second = script(&[false], [Step::Quiet, input(MUTTER, 1)]);
    let History {
        events,
        last_release,
    } = run(true, [first, second]);
    assert_eq!(
        wakes(&events),
        [WakeEvent::WakeRequested, WakeEvent::IndependentInput]
    );
    let [_, initial, wake, loss, ready_after, recovery, input] = events.as_slice() else {
        panic!("unexpected updates: {events:?}");
    };
    assert_eq!(initial.inhibition, Some(Inhibited));
    assert_eq!(wake.wake, Some(WakeEvent::WakeRequested));
    assert!(matches!(
        loss.activity,
        Some(ActivityObservation::Unavailable(_))
    ));
    assert!(matches!(loss.inhibition, Some(Unavailable(_))));
    assert_eq!(ready_after.activity, Some(measured(ActivityState::Unknown)));
    assert_eq!(recovery.inhibition, Some(Clear));
    assert_eq!(last_release, None);
    assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
}

#[test]
fn manager_absence_loss_and_recovery_never_reset_the_input_watch() {
    use Step::Quiet;
    for inhibited in [false, true] {
        let mut bus = script(
            &[inhibited, false],
            [
                input(MUTTER, 1),
                owner(MANAGER, "", SESSION),
                Quiet,
                owner(MANAGER, SESSION, ""),
                input(MUTTER, IDLE),
                input(MUTTER, 2),
                owner(MANAGER, "", ":1.22"),
                Quiet,
                input(MUTTER, IDLE),
                input(MUTTER, 3),
            ],
        );
        bus.manager = None;
        let History {
            events,
            last_release,
        } = run(true, [bus]);
        assert_eq!(events[0].activity, Some(ready()));
        let loss = events
            .iter()
            .position(|u| matches!(u.inhibition, Some(Unavailable(_))))
            .unwrap();
        let next = events[loss + 1..]
            .iter()
            .find(|u| u.wake.is_some())
            .unwrap();
        assert_eq!(
            next.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::Active,
                mode: if inhibited {
                    ObservationMode::PushWithPull
                } else {
                    ObservationMode::Push
                }
            })
        );
        let initial = if inhibited { Inhibited } else { Clear };
        assert!(
            matches!(statuses(&events).as_slice(),[Absent,first,Unavailable(_),Clear] if *first==initial)
        );
        assert_eq!(last_release, None);
        assert_eq!(wakes(&events), [WakeEvent::IndependentInput; 3]);
    }
}

#[test]
fn owner_replacement_during_refresh_preserves_input_and_rejects_stale_signals() {
    use Step::Quiet;
    let History {
        events,
        last_release,
    } = run(
        true,
        [script(
            &[true, false, false],
            [
                Quiet,
                change(SESSION, "InhibitorRemoved"),
                input(MUTTER, 1),
                owner(MANAGER, SESSION, ":1.22"),
                change(SESSION, "InhibitorAdded"),
                Quiet,
                owner(GNOME_SCREEN_SAVER_NAME, SAVER, ":1.21"),
                provider(SAVER, "WakeUpScreen"),
                provider(":1.21", "ActiveChanged"),
                owner(GNOME_IDLE_MONITOR_NAME, MUTTER, ":1.20"),
                input(MUTTER, 3),
                input(":1.20", 3),
            ],
        )],
    );
    assert!(matches!(
        statuses(&events).as_slice(),
        [Inhibited, Unavailable(_), Clear]
    ));
    assert_eq!(
        wakes(&events),
        [
            WakeEvent::IndependentInput,
            WakeEvent::ProviderActive,
            WakeEvent::IndependentInput
        ]
    );
    assert_eq!(last_release, None);
    let activity: Vec<_> = events
        .iter()
        .filter(|u| u.inhibition.is_none() && u.wake.is_none())
        .filter_map(|u| u.activity.clone())
        .collect();
    assert!(
        matches!(activity.as_slice(), [before, ActivityObservation::Unavailable(_), after] if *before==ready() && *after==ready())
    );
}

#[test]
fn inhibition_only_uses_no_activity_services_and_activity_failure_keeps_inhibition() {
    for activity in [false, true] {
        let mut bus = script(
            &[true, false],
            [
                Step::Quiet,
                change(SESSION, "InhibitorRemoved"),
                Step::Quiet,
            ],
        );
        bus.mutter = None;
        let History {
            events,
            last_release,
        } = run(activity, [bus]);
        assert_eq!(statuses(&events), [Inhibited, Clear]);
        assert_eq!(last_release, Some(events.last().unwrap().observed_at));
        assert_eq!(events[0].activity.is_some(), activity);
        if activity {
            assert!(matches!(
                events[0].activity,
                Some(ActivityObservation::Unavailable(_))
            ));
        }
        assert!(wakes(&events).is_empty());
    }
}

pub(crate) fn wakes_across_mutter_replacement(
    refreshes: usize,
    step_duration: Duration,
) -> Vec<AdapterUpdate> {
    let mut steps = vec![
        Step::Quiet,
        provider(SAVER, "WakeUpScreen"),
        owner(GNOME_IDLE_MONITOR_NAME, MUTTER, ":1.20"),
        input(":1.20", 2),
        provider(SAVER, "WakeUpScreen"),
        // A later replacement supersedes both earlier availability readings.
        owner(GNOME_IDLE_MONITOR_NAME, ":1.20", ":1.21"),
    ];
    let mut readings = vec![false];
    for _ in 0..refreshes {
        steps.extend([
            change(SESSION, "InhibitorAdded"),
            Step::Quiet,
            change(SESSION, "InhibitorRemoved"),
            Step::Quiet,
        ]);
        readings.extend([true, false]);
    }
    let mut bus = script(&readings, steps);
    bus.step_duration = step_duration;
    run(true, [bus]).events
}

// Exercise the same worker loop as the native runner. The bus delivers one
// watch firing inside grace, then the next watch fires after the threshold.
pub(crate) fn through_lock_grace(
    source: &GnomeSource,
    start: Instant,
    publish: impl FnMut(AdapterUpdate),
) {
    let stop = AtomicBool::new(false);
    let clock = Cell::new(start);
    let mut steps = vec![
        Step::Quiet,
        change(SESSION, "InhibitorAdded"),
        Step::Quiet,
        input(MUTTER, 1),
    ];
    // No idle or release to trigger a rearm. The independent request must
    // cover the first input after grace even while the runner is blocked.
    steps.extend((0..97).map(|_| Step::Quiet));
    steps.extend([
        input(MUTTER, 2),
        change(SESSION, "InhibitorRemoved"),
        Step::Quiet,
    ]);
    // Keep changing inhibition beyond a whole queue of updates. Losing an
    // inhibited owner and recovering clear must preserve the release at 1030ms.
    let mut readings = vec![false, true, false];
    for _ in 0..32 {
        steps.extend([
            change(SESSION, "InhibitorAdded"),
            Step::Quiet,
            owner(MANAGER, SESSION, ""),
            owner(MANAGER, "", SESSION),
            Step::Quiet,
        ]);
        readings.extend([true, false]);
    }

    steps.push(input(MUTTER, 3));
    let mut bus = script(&readings, steps);
    bus.expected_arms = [
        start,
        start + Duration::from_secs(1),
        start + Duration::from_millis(1040),
    ]
    .into();
    let mut sequence = Some(bus);
    source.run_with(
        &stop,
        || {
            Ok(Bus {
                script: sequence.take().unwrap(),
                clock: &clock,
                stop: &stop,
                next_watch: 0,
                activity: true,
                matches: vec![],
            })
        },
        |_| panic!("unexpected retry"),
        || clock.get(),
        None,
        publish,
    );
}

#[test]
fn expired_idle_read_cannot_starve_disconnect_loss_or_reconnect() {
    let source = GnomeSource::new(true, true);
    source.push_activity().unwrap().set_idle_interval(INTERVAL);
    let pull = source.pull_activity().unwrap();
    let (request, done) = PullRequest::new(Arc::default());
    let mut request = Some(request);
    let mut first = script(
        &[true],
        [
            Step::Quiet,
            Step::Disconnect,
            provider(SAVER, "WakeUpScreen"),
        ],
    );
    first.defer = Some("GetIdletime");
    let mut scripts = [first, script(&[false], [Step::Quiet])].into_iter();
    let stop = AtomicBool::new(false);
    let clock = Cell::new(Instant::now());
    let mut events = Vec::new();
    let mut gate = inhibition_gate(&source);
    source.run_with(
        &stop,
        || {
            Ok(Bus {
                script: scripts.next().unwrap(),
                clock: &clock,
                stop: &stop,
                next_watch: 0,
                activity: true,
                matches: vec![],
            })
        },
        |_| assert_eq!(done.try_recv(), Ok(PullOutcome::Failed)),
        || clock.get(),
        None,
        |update| {
            gate.apply(&update);
            match update.inhibition {
                Some(Inhibited) => pull.query(request.take().unwrap()),
                Some(Unavailable(_)) => {
                    assert!(matches!(
                        update.activity,
                        Some(ActivityObservation::Unavailable(_))
                    ));
                    assert_eq!(done.try_recv(), Err(mpsc::TryRecvError::Empty));
                    assert_eq!(
                        events.last().and_then(|u: &AdapterUpdate| u.wake),
                        Some(WakeEvent::WakeRequested)
                    );
                }
                _ => {}
            }
            events.push(update);
        },
    );
    assert!(matches!(
        statuses(&events).as_slice(),
        [Inhibited, Unavailable(_), Clear]
    ));
    assert_eq!(
        gate.maintained().contributions[0]
            .diagnostics
            .last_release_at,
        None
    );
}

#[test]
fn expired_retired_registration_cannot_starve_disconnect() {
    let mut first = script(
        &[true],
        [
            Step::Quiet,
            owner(GNOME_IDLE_MONITOR_NAME, MUTTER, ""),
            Step::Disconnect,
            provider(SAVER, "WakeUpScreen"),
        ],
    );
    first.defer = Some("AddIdleWatch");
    let history = run(true, [first, script(&[false], [Step::Quiet])]);
    assert!(matches!(
        statuses(&history.events).as_slice(),
        [Inhibited, Unavailable(_), Clear]
    ));
    assert_eq!(wakes(&history.events), [WakeEvent::WakeRequested]);
}

#[test]
fn input_deadline_reached_during_manager_lookup_arms_before_waiting() {
    let start = Instant::now();
    let clock = Cell::new(start);
    let stop = AtomicBool::new(false);
    let source = GnomeSource::new(true, true);
    let push = source.push_activity().unwrap();
    push.set_idle_interval(INTERVAL);
    push.watch_next_input(start + Duration::from_secs(1));
    // The first input consumes the one-shot at +40 ms. SessionManager
    // acquires its name at +990 ms and lookup returns at +1000 ms.
    let mut steps = vec![Step::Quiet, Step::Quiet, Step::Quiet, input(MUTTER, 1)];
    steps.extend((0..94).map(|_| Step::Quiet));
    steps.extend([owner(MANAGER, "", SESSION), Step::NextInput(2)]);
    let mut bus = script(&[], steps);
    bus.lookup_delay = Duration::from_millis(10);
    bus.defer = Some("IsInhibited");
    bus.expected_arms = [start, start + Duration::from_secs(1)].into();
    let mut bus = Some(bus);
    let mut inputs = Vec::new();
    source.run_with(
        &stop,
        || {
            Ok(Bus {
                script: bus.take().unwrap(),
                clock: &clock,
                stop: &stop,
                next_watch: 0,
                activity: true,
                matches: vec![],
            })
        },
        |_| panic!("unexpected retry"),
        || clock.get(),
        None,
        |update| {
            if update.wake == Some(WakeEvent::IndependentInput) {
                inputs.push(update.observed_at);
            }
        },
    );
    assert_eq!(
        inputs,
        [
            start + Duration::from_millis(40),
            start + Duration::from_micros(1_000_500)
        ]
    );
}

#[test]
fn shared_disconnect_during_is_inhibited_keeps_queued_input_and_reports_one_loss() {
    check_method_disconnect("IsInhibited");
}

#[test]
fn shared_disconnect_during_rearm_keeps_the_firing_and_reports_one_loss() {
    check_method_disconnect("AddUserActiveWatch");
}

pub(crate) struct PrivateSession {
    start: Instant,
    push: Arc<dyn PushActivity>,
    pull: Option<Arc<dyn PullActivity>>,
    reconnect: mpsc::Sender<String>,
    pause: mpsc::Sender<mpsc::Receiver<()>>,
    gate: Inhibition,
    service: Connection,
    daemon: PrivateDbusDaemon,
    clock_ms: std::sync::Arc<AtomicU64>,
    updates: mpsc::Receiver<AdapterUpdate>,
}

impl PrivateSession {
    fn startup(&mut self) -> [AdapterUpdate; 2] {
        let activity = self.receive();
        assert_eq!(activity.activity, Some(ready()));
        assert_eq!(activity.inhibition, None);
        let inhibition = self.receive();
        assert_eq!(inhibition.activity, Some(measured(ActivityState::Unknown)));
        assert_eq!(inhibition.inhibition, Some(Inhibited));
        [activity, inhibition]
    }

    fn restart(&mut self) -> AdapterUpdate {
        let (daemon, service) = private_bus();
        self.reconnect.send(daemon.address().to_owned()).unwrap();
        self.clock_ms.store(7400, Ordering::Release);
        self.daemon.stop_daemon();
        let loss = self.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert!(matches!(loss.inhibition, Some(Unavailable(_))));
        self.daemon = daemon;
        self.service = service;
        loss
    }

    fn register_idle(service: &Connection) {
        let idle = Self::next_call_on(service, "AddIdleWatch");
        assert_eq!(idle.read1::<u64>().unwrap(), 10000);
        service
            .channel()
            .send(idle.method_return().append1(IDLE))
            .unwrap();
        service.channel().flush();
    }

    fn expect_removal(&self, id: u32) {
        let remove = self.next_call("RemoveWatch");
        assert_eq!(
            remove.destination().unwrap().to_string(),
            self.service.unique_name().to_string()
        );
        assert_eq!(remove.read1::<u32>().unwrap(), id);
        self.send(remove.method_return());
    }

    fn initial_calls(&self) -> (Message, Message) {
        Self::register_idle(&self.service);
        let initial = self.next_call("IsInhibited");
        (self.next_call("AddUserActiveWatch"), initial)
    }

    fn request_input(&self) -> Message {
        self.push.watch_next_input(self.start);
        self.next_call("AddUserActiveWatch")
    }

    fn query(&self, cancel: Arc<AtomicBool>) -> mpsc::Receiver<PullOutcome> {
        let (request, done) = PullRequest::new(cancel);
        self.pull.as_ref().unwrap().query(request);
        done
    }

    fn next_call(&self, member: &str) -> Message {
        Self::next_call_on(&self.service, member)
    }

    fn next_call_on(service: &Connection, member: &str) -> Message {
        loop {
            let msg = service
                .channel()
                .blocking_pop_message(Duration::from_secs(5))
                .unwrap()
                .expect("expected GNOME method call");
            if msg.msg_type() == dbus::MessageType::MethodCall {
                assert_eq!(msg.member().unwrap().to_string(), member);
                return msg;
            }
        }
    }

    fn send(&self, msg: Message) {
        self.service.channel().send(msg).unwrap();
        self.service.channel().flush();
    }

    fn fire(&self, id: u32) {
        self.send(
            Message::new_signal(
                GNOME_IDLE_MONITOR_PATH,
                GNOME_IDLE_MONITOR_INTERFACE,
                "WatchFired",
            )
            .unwrap()
            .append1(id),
        );
    }

    fn wake_screen(&self) {
        self.send(screen_saver_signal("WakeUpScreen"));
    }

    fn inhibitor_change(&self, member: &str) {
        self.send(
            Message::new_signal("/org/gnome/SessionManager", MANAGER, member)
                .unwrap()
                .append1(dbus::Path::new("/inhibitor/1").unwrap()),
        );
    }

    fn refresh(&self) -> Message {
        self.inhibitor_change("InhibitorRemoved");
        self.next_call("IsInhibited")
    }

    fn receive(&mut self) -> AdapterUpdate {
        let update = self.updates.recv_timeout(Duration::from_secs(5)).unwrap();
        self.gate.apply(&update);
        update
    }
}

fn with_private_session(start: Instant, test: impl FnOnce(&mut PrivateSession)) {
    with_private_bus(start, |session| {
        let (watch, initial) = session.initial_calls();
        session.send(watch.method_return().append1(7u32));
        session.send(initial.method_return().append1(true));
        test(session);
    });
}

fn screen_saver_signal(member: &str) -> Message {
    Message::new_signal(
        GNOME_SCREEN_SAVER_PATH,
        GNOME_SCREEN_SAVER_INTERFACE,
        member,
    )
    .unwrap()
}

fn private_bus() -> (PrivateDbusDaemon, Connection) {
    let daemon = PrivateDbusDaemon::start().unwrap();
    let service = Connection::new_address(daemon.address()).unwrap();
    for name in [
        GNOME_SHELL_NAME,
        GNOME_SCREEN_SAVER_NAME,
        GNOME_IDLE_MONITOR_NAME,
        MANAGER,
    ] {
        service.request_name(name, false, false, true).unwrap();
    }
    (daemon, service)
}

fn with_private_bus(start: Instant, test: impl FnOnce(&mut PrivateSession)) {
    with_prepared_bus(start, None, |_| {}, test);
}

// The first wake lets the runner free space after a failed publication.
// Each subsequent owner change arrives during a wait, never during a drain.
pub(crate) fn measure_during_bus_traffic(
    start: Instant,
    updates: UpdateSender,
    mut open_queue: impl FnMut(),
) {
    let source = GnomeSource::new(true, true);
    source.push_activity().unwrap().set_idle_interval(INTERVAL);
    let pull = source.pull_activity().unwrap();
    let (request, done) = PullRequest::new(Arc::default());
    let mut request = Some(request);
    let stop = AtomicBool::new(false);
    let clock = Cell::new(start);
    let mut steps = vec![Step::Quiet, Step::Quiet, provider(SAVER, "WakeUpScreen")];
    steps.extend((0..100).map(Step::NextOwnerChange));
    let mut traffic = script(&[true], steps);
    traffic.idle_ms = Some(1000);
    let mut traffic = Some(traffic);
    source.run_with(
        &stop,
        || {
            Ok(Bus {
                script: traffic.take().unwrap(),
                clock: &clock,
                stop: &stop,
                next_watch: 0,
                activity: true,
                matches: vec![],
            })
        },
        |_| panic!("unexpected retry"),
        || clock.get(),
        Some(updates.as_ref()),
        |update| {
            if update.inhibition == Some(Inhibited) {
                clock.set(start + Duration::from_secs(5));
                pull.query(request.take().unwrap());
            } else if update.wake == Some(WakeEvent::WakeRequested) {
                open_queue();
            }
        },
    );
    // The script stops the worker on exhaustion, without a quiet interval.
    assert_eq!(done.try_recv(), Ok(PullOutcome::Updated));
}

pub(crate) fn with_runner_queue(
    start: Instant,
    updates: UpdateSender,
    test: impl FnOnce(&mut PrivateSession, ActivityCapabilities),
) {
    with_prepared_bus(
        start,
        Some(updates),
        |_| {},
        |s| {
            let (watch, initial) = s.initial_calls();
            s.send(watch.method_return().append1(7u32));
            s.send(initial.method_return().append1(true));
            s.startup();
            s.clock_ms.store(5000, Ordering::Release);
            let handles = ActivityCapabilities {
                push: Some(s.push.clone()),
                pull: s.pull.clone(),
            };
            test(s, handles);
        },
    );
}

impl PrivateSession {
    pub(crate) fn reply_to_saturated_query(&mut self) {
        let get = self.next_call("GetIdletime");
        // Put a real provider wake in the reserved tail before the measurement.
        self.wake_screen();
        assert_eq!(self.receive().wake, Some(WakeEvent::WakeRequested));
        self.send(get.method_return().append1(1000u64));
    }

    pub(crate) fn refresh_while_saturated(&mut self) {
        self.clock_ms.store(6000, Ordering::Release);
        let change = self.refresh();
        self.send(change.method_return().append1(true));
        let refresh = self.receive();
        assert_eq!(refresh.inhibition, Some(Inhibited));
        assert_eq!(refresh.observed_at, self.start + Duration::from_secs(6));
    }

    pub(crate) fn release_inhibitor(&mut self) -> AdapterUpdate {
        let change = self.refresh();
        self.send(change.method_return().append1(false));
        let release = self.receive();
        assert_eq!(release.inhibition, Some(Clear));
        release
    }
}

fn with_prepared_bus(
    start: Instant,
    runner: Option<UpdateSender>,
    prepare: impl FnOnce(&PrivateSession),
    test: impl FnOnce(&mut PrivateSession),
) {
    let (daemon, service) = private_bus();
    let address = Cell::new(daemon.address().to_owned());
    let (reconnect, retries) = mpsc::channel();
    let (tx, updates) = mpsc::channel();
    let (pause, pauses) = mpsc::channel::<mpsc::Receiver<()>>();
    let clock_ms = std::sync::Arc::new(AtomicU64::new(0));
    std::thread::scope(|scope| {
        let source = GnomeSource::new(true, true);
        let push = source.push_activity().unwrap();
        push.set_idle_interval(INTERVAL);
        let mut session = PrivateSession {
            start,
            push,
            pull: source.pull_activity(),
            reconnect,
            pause,
            gate: inhibition_gate(&source),
            service,
            daemon,
            updates,
            clock_ms: clock_ms.clone(),
        };
        prepare(&session);
        scope.spawn(move || {
            source.run_with(
                &AtomicBool::new(false),
                || {
                    let client = DbusSessionBusClient::new_address(&address.take())?;
                    Ok(Box::new(client) as Box<dyn SessionBusClient + Send>)
                },
                |stop| match retries.try_recv() {
                    Ok(next) => {
                        // Advance through wait_for_retry without sleeping.
                        clock_ms.fetch_add(2000, Ordering::AcqRel);
                        address.set(next);
                    }
                    Err(_) => stop.store(true, Ordering::Release),
                },
                || start + Duration::from_millis(clock_ms.load(Ordering::Acquire)),
                Some(runner.as_deref().unwrap_or(&tx)),
                |update| {
                    let resume = pauses.try_recv().ok();
                    if let Some(runner) = &runner {
                        let _ = runner.send(update.clone());
                    }
                    let _ = tx.send(update);
                    if let Some(resume) = resume {
                        resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                },
            );
        });
        test(&mut session);
    });
}

#[test]
fn initial_screen_saver_lookup_validates_wakes_before_and_between_queued_transfers() {
    let (resume, wait) = mpsc::channel();
    with_prepared_bus(
        Instant::now(),
        None,
        |session| {
            // Hold the worker after subscription but before its first owner lookup.
            session
                .service
                .release_name(GNOME_IDLE_MONITOR_NAME)
                .unwrap();
            session.pause.send(wait).unwrap();
        },
        |session| {
            assert!(matches!(
                session.receive().activity,
                Some(ActivityObservation::Unavailable(_))
            ));
            let middle = Connection::new_address(session.daemon.address()).unwrap();
            let last = Connection::new_address(session.daemon.address()).unwrap();
            for successor in [&middle, &last] {
                successor
                    .request_name(GNOME_SCREEN_SAVER_NAME, false, false, false)
                    .unwrap();
            }
            // The Mutter acquisition triggers the first lookup. The daemon will
            // already report the last owner when the worker dispatches it.
            session
                .service
                .request_name(GNOME_IDLE_MONITOR_NAME, false, false, true)
                .unwrap();
            session.wake_screen();
            // The future owner cannot activate the provider yet. Its round
            // trip puts the signal before the first transfer on the daemon.
            last.channel()
                .send(screen_saver_signal("ActiveChanged").append1(false))
                .unwrap();
            last.request_name("org.example.Barrier", false, false, true)
                .unwrap();
            session
                .service
                .release_name(GNOME_SCREEN_SAVER_NAME)
                .unwrap();
            middle
                .channel()
                .send(screen_saver_signal("WakeUpScreen"))
                .unwrap();
            middle.release_name(GNOME_SCREEN_SAVER_NAME).unwrap();
            resume.send(()).unwrap();

            let initial = session.next_call("IsInhibited");
            PrivateSession::register_idle(&session.service);
            let watch = session.next_call("AddUserActiveWatch");
            session.send(watch.method_return().append1(7u32));
            session.send(initial.method_return().append1(true));
            assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
            assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
            assert_eq!(session.receive().activity, Some(ready()));
            assert_eq!(session.receive().inhibition, Some(Inhibited));
        },
    );
}

#[test]
fn initial_inhibition_before_watch_registration_keeps_its_observation_time() {
    let start = Instant::now();
    with_private_bus(start, |session| {
        let (watch, initial) = session.initial_calls();
        session.send(initial.method_return().append1(true));
        let snapshot = session.receive();
        assert_eq!(snapshot.activity, None);
        assert_eq!(snapshot.inhibition, Some(Inhibited));
        assert_eq!(snapshot.observed_at, start);
        assert!(!session.gate.can_blank(start));

        session.wake_screen();
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
        session.clock_ms.store(500, Ordering::Release);
        session.send(watch.method_return().append1(7u32));
        let activity = session.receive();
        assert_eq!(activity.activity, Some(measured(ActivityState::Unknown)));
        assert_eq!(activity.inhibition, None);
        assert_eq!(activity.observed_at, start + Duration::from_millis(500));
    });
}

fn check_method_disconnect(interrupted: &str) {
    with_private_session(Instant::now(), |session| {
        session.startup();
        if interrupted == "IsInhibited" {
            let _pending = session.refresh();
            session.fire(7);
            // Round trip on the same connection before stopping the daemon.
            session
                .service
                .request_name("org.example.Barrier", false, false, true)
                .unwrap();
        } else {
            session
                .push
                .watch_next_input(session.start + Duration::from_millis(1));
            session.fire(7);
            let input = session.receive();
            assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
            session.clock_ms.store(1, Ordering::Release);
            session.next_call(interrupted);
        }
        session.daemon.stop_daemon();
        if interrupted == "IsInhibited" {
            let input = session.receive();
            assert_eq!(input.wake, Some(WakeEvent::IndependentInput), "{input:?}");
        }
        let loss = session.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert!(matches!(loss.inhibition, Some(Unavailable(_))));
        assert_eq!(
            session.updates.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    });
}

pub(crate) fn input_during_refresh(start: Instant, mut apply: impl FnMut(AdapterUpdate)) {
    with_private_session(start, |session| {
        session.startup().into_iter().for_each(&mut apply);
        session.clock_ms.store(700, Ordering::Release);
        let pending = session.refresh();
        session.clock_ms.store(800, Ordering::Release);
        session.fire(7);
        let input = session.receive();
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput), "{input:?}");
        apply(input);
        // Both publication and rearm must precede the SessionManager reply.
        let rearm = session.request_input();
        session.send(rearm.method_return().append1(8u32));
        session.clock_ms.store(1200, Ordering::Release);
        session.send(pending.method_return().append1(false));
        let release = session.receive();
        assert_eq!(release.inhibition, Some(Clear));
        apply(release);
        session.clock_ms.store(1300, Ordering::Release);
        session.fire(8);
        apply(session.receive());
    });
}

#[test]
fn inhibitor_change_before_reply_survives_mutter_rearm() {
    with_private_session(Instant::now(), |session| {
        session.startup();
        let pending = session.refresh();
        session.inhibitor_change("InhibitorAdded");
        session.fire(7);
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));
        let rearm = session.request_input();
        // The stale Clear arrives while the worker waits for the watch ID.
        session.send(pending.method_return().append1(false));
        session.send(rearm.method_return().append1(8u32));
        session.send(
            session
                .next_call("IsInhibited")
                .method_return()
                .append1(true),
        );
        assert_eq!(session.receive().inhibition, Some(Inhibited));
    });
}

#[test]
fn mutter_replacement_rejects_queued_wake_before_screen_saver_reacquisition() {
    with_private_session(Instant::now(), |session| {
        session.startup();
        let pending = session.refresh();
        let replacement = Connection::new_address(session.daemon.address()).unwrap();
        // Queue the successor so releasing Mutter transfers the name directly.
        replacement
            .request_name(GNOME_IDLE_MONITOR_NAME, false, false, false)
            .unwrap();
        let (resume, wait) = mpsc::channel();
        session.pause.send(wait).unwrap();
        session.wake_screen();
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));

        // Queue the whole sequence before the worker can look up either owner.
        session
            .service
            .release_name(GNOME_SCREEN_SAVER_NAME)
            .unwrap();
        session
            .service
            .release_name(GNOME_IDLE_MONITOR_NAME)
            .unwrap();
        session.wake_screen();
        session
            .service
            .request_name(GNOME_SCREEN_SAVER_NAME, false, false, true)
            .unwrap();
        session.send(pending.method_return().append1(false));
        resume.send(()).unwrap();

        let loss = session.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        PrivateSession::register_idle(&replacement);
        let watch = PrivateSession::next_call_on(&replacement, "AddUserActiveWatch");
        // The reply follows the stale wake on the same connection. No wake
        // may precede the confirmed release, even while the new watch is pending.
        let release = session.receive();
        assert_eq!(release.inhibition, Some(Clear), "{release:?}");
        assert_eq!(release.wake, None);
        session.wake_screen();
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
        replacement
            .channel()
            .send(watch.method_return().append1(8u32))
            .unwrap();
        replacement.channel().flush();
        assert_eq!(session.receive().activity, Some(ready()));
    });
}

#[test]
fn owner_loss_while_waiting_discards_the_old_reply_during_recovery() {
    with_private_session(Instant::now(), |session| {
        session.startup();
        let old = session.refresh();
        session.service.release_name(MANAGER).unwrap();
        let loss = session.receive();
        assert!(
            matches!(loss.inhibition, Some(Unavailable(reason)) if reason.contains("owner changed"))
        );
        assert_eq!(loss.activity, None);
        session
            .service
            .request_name(MANAGER, false, false, true)
            .unwrap();
        let new = session.next_call("IsInhibited");
        session.send(old.method_return().append1(true));
        session.send(new.method_return().append1(false));
        assert_eq!(session.receive().inhibition, Some(Clear));
    });
}

#[test]
fn is_inhibited_reply_preserves_release_while_mutter_rearm_is_pending() {
    let start = Instant::now();
    with_private_session(start, |session| {
        session.startup();
        let query = session.refresh();
        session.clock_ms.store(600, Ordering::Release);
        session.fire(7);
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));
        let rearm = session.request_input();

        // Require publication while Mutter still owes the worker a watch ID.
        // Only the test controls when the second reply can arrive.
        session.clock_ms.store(650, Ordering::Release);
        session.send(query.method_return().append1(false));
        let release = session.receive();
        let at = start + Duration::from_millis(650);
        assert_eq!(release.inhibition, Some(Clear), "{release:?}");
        assert_eq!(release.observed_at, at);
        assert_eq!(
            session.gate.maintained().contributions[0]
                .diagnostics
                .last_release_at,
            Some(at)
        );

        session.clock_ms.store(1100, Ordering::Release);
        session.send(rearm.method_return().append1(8u32));
        session.fire(8);
        let input = session.receive();
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
        assert_eq!(input.observed_at, start + Duration::from_millis(1100));

        assert!(!session.gate.can_blank(at + Duration::from_millis(9999)));
        assert!(session.gate.can_blank(at + Duration::from_secs(10)));
    });
}

#[test]
fn a_pending_rearm_does_not_block_a_new_refresh_or_drop_inhibition_on_failure() {
    with_private_session(Instant::now(), |session| {
        session.startup();
        session.fire(7);
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));
        let rearm = session.request_input();

        // The old one-shot has fired. Its ID cannot supply another wake.
        session.fire(7);
        session.inhibitor_change("InhibitorAdded");
        let query = session.next_call("IsInhibited");
        session.send(query.method_return().append1(true));
        assert_eq!(session.receive().inhibition, Some(Inhibited));

        // A malformed watch reply affects only Mutter.
        session.send(rearm.method_return().append1(false));
        let loss = session.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert_eq!(loss.inhibition, None);
        assert!(!session.gate.maintained().allowed);
    });
}

#[test]
fn disconnect_drains_the_rearm_reply_before_its_watch_firing() {
    let start = Instant::now();
    with_private_session(start, |session| {
        session.startup();
        session.clock_ms.store(500, Ordering::Release);
        session.fire(7);
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));
        let rearm = session.request_input();

        // Pause the dispatcher at an observed ScreenSaver signal. The next
        // read will encounter both the watch reply and its firing at EOF.
        let (resume, wait) = mpsc::channel();
        session.pause.send(wait).unwrap();
        session.wake_screen();
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
        session.send(rearm.method_return().append1(8u32));
        session.clock_ms.store(1200, Ordering::Release);
        session.fire(8);
        session
            .service
            .request_name("org.example.Barrier", false, false, true)
            .unwrap();
        session.daemon.stop_daemon();
        resume.send(()).unwrap();

        let input = session.receive();
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput), "{input:?}");
        assert_eq!(input.observed_at, start + Duration::from_millis(1200));
        let loss = session.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert!(matches!(loss.inhibition, Some(Unavailable(_))));
        assert_eq!(
            session.updates.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    });
}

#[test]
fn queued_mutter_loss_during_disconnect_invalidates_a_pending_rearm() {
    with_private_session(Instant::now(), |s| {
        s.startup();
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        let rearm = s.request_input();
        let (resume, wait) = mpsc::channel();
        s.pause.send(wait).unwrap();
        s.wake_screen();
        assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));

        // Queue the ownership change ahead of both the reply and firing.
        // The daemon round trip ensures it forwarded all three before EOF.
        s.service.release_name(GNOME_IDLE_MONITOR_NAME).unwrap();
        s.send(rearm.method_return().append1(8u32));
        s.fire(8);
        s.wake_screen();
        s.service
            .request_name("org.example.Barrier", false, false, true)
            .unwrap();
        s.daemon.stop_daemon();
        resume.send(()).unwrap();

        let wake = s.receive();
        assert_eq!(wake.wake, Some(WakeEvent::WakeRequested), "{wake:?}");
        let loss = s.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert!(matches!(loss.inhibition, Some(Unavailable(_))));
        assert_eq!(
            s.updates.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    });
}

#[test]
fn late_idle_registration_after_timeout_gets_removed_before_retry() {
    check_late_registration(false);
}

#[test]
fn late_idle_registration_after_timeout_also_cleans_up_an_earlier_owners_reply() {
    check_late_registration(true);
}

fn check_late_registration(reacquire: bool) {
    with_private_bus(Instant::now(), |s| {
        let first = s.next_call("AddIdleWatch");
        let initial = s.next_call("IsInhibited");
        s.send(initial.method_return().append1(true));
        assert_eq!(s.receive().inhibition, Some(Inhibited));

        let mut replies = Vec::new();
        if reacquire {
            s.service.release_name(GNOME_IDLE_MONITOR_NAME).unwrap();
            assert!(matches!(
                s.receive().activity,
                Some(ActivityObservation::Unavailable(_))
            ));
            s.service
                .request_name(GNOME_IDLE_MONITOR_NAME, false, false, true)
                .unwrap();
            replies.push((s.next_call("AddIdleWatch"), 62u32));
        }
        replies.push((first, 61u32));

        // The current registration expires last. Wait for its timeout,
        // then answer in reverse order on the original connection.
        let loss = s.receive();
        assert!(
            matches!(loss.activity, Some(ActivityObservation::Unavailable(reason)) if reason.contains("timed out"))
        );
        assert_eq!(loss.inhibition, None);
        for (call, id) in &replies {
            s.send(call.method_return().append1(*id));
        }
        s.wake_screen();
        assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
        s.clock_ms.store(2000, Ordering::Release);
        s.wake_screen();
        assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));

        for (_, id) in replies {
            s.expect_removal(id);
        }
        PrivateSession::register_idle(&s.service);
        let input = s.next_call("AddUserActiveWatch");
        s.send(input.method_return().append1(7u32));
        assert_eq!(s.receive().activity, Some(measured(ActivityState::Unknown)));
        s.fire(61);
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        assert_eq!(s.release_inhibitor().inhibition, Some(Clear));
    });
}

#[test]
fn late_idle_registration_after_mutter_name_loss_removes_only_the_retired_watch() {
    with_private_bus(Instant::now(), |s| {
        let retired = s.next_call("AddIdleWatch");
        let initial = s.next_call("IsInhibited");
        s.send(initial.method_return().append1(true));
        assert_eq!(s.receive().inhibition, Some(Inhibited));

        s.service.release_name(GNOME_IDLE_MONITOR_NAME).unwrap();
        assert!(matches!(
            s.receive().activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        s.service
            .request_name(GNOME_IDLE_MONITOR_NAME, false, false, true)
            .unwrap();
        let replacement = s.next_call("AddIdleWatch");

        // The same connection now owes two replies. Only the second ID
        // belongs to the current pair, even though the unique owner matches.
        s.send(retired.method_return().append1(61u32));
        s.send(replacement.method_return().append1(IDLE));
        s.expect_removal(61);
        let input = s.next_call("AddUserActiveWatch");
        s.send(input.method_return().append1(7u32));
        assert_eq!(s.receive().activity, Some(measured(ActivityState::Unknown)));
        s.clock_ms.store(11000, Ordering::Release);
        s.fire(61);
        s.wake_screen();
        assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
        s.fire(IDLE);
        assert_eq!(
            s.receive().activity,
            Some(measured(ActivityState::LastActiveAt(
                s.start + Duration::from_secs(1)
            )))
        );
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
    });
}

#[test]
fn mutter_recovery_keeps_inhibition_live_until_the_replacement_watch_reply() {
    let start = Instant::now();
    with_private_session(start, |session| {
        session.startup();
        let query = session.refresh();
        session.send(query.method_return().append1(false));
        assert_eq!(session.receive().inhibition, Some(Clear));
        session.clock_ms.store(11000, Ordering::Release);
        assert!(session.gate.can_blank(start + Duration::from_secs(11)));

        session.inhibitor_change("InhibitorAdded");
        let inhibit = session.next_call("IsInhibited");
        session
            .service
            .release_name(GNOME_IDLE_MONITOR_NAME)
            .unwrap();
        let loss = session.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert_eq!(loss.inhibition, None);
        session
            .service
            .request_name(GNOME_IDLE_MONITOR_NAME, false, false, true)
            .unwrap();
        // Both client connections survived the name change. Require removal
        // of both old IDs on the original unique owner before re-registration.
        for id in [IDLE, 7] {
            session.expect_removal(id);
        }
        PrivateSession::register_idle(&session.service);
        let watch = session.next_call("AddUserActiveWatch");

        // Require reconciliation before permitting the watch reply.
        session.clock_ms.store(11200, Ordering::Release);
        session.send(inhibit.method_return().append1(true));
        let update = session.receive();
        assert_eq!(update.inhibition, Some(Inhibited), "{update:?}");
        assert_eq!(update.activity, None);
        assert_eq!(update.observed_at, start + Duration::from_millis(11200));
        assert!(!session.gate.can_blank(start + Duration::from_millis(11500)));

        session.clock_ms.store(11800, Ordering::Release);
        session.send(watch.method_return().append1(8u32));
        assert_eq!(
            session.receive().activity,
            Some(measured(ActivityState::Unknown))
        );
        session.fire(7);
        session.wake_screen();
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
        session.fire(8);
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));
        assert!(!session.gate.maintained().allowed);
    });
}

// Drive the real worker through transport loss and a new connection. Keep
// Mutter pending until the runner has checked the automatic blank deadline.
pub(crate) fn reconnect_with_pending_watch(start: Instant, mut apply: impl FnMut(AdapterUpdate)) {
    with_private_session(start, |session| {
        session.startup().into_iter().for_each(&mut apply);
        apply(session.restart());
        let (watch, initial) = session.initial_calls();
        // An observed inhibitor change invalidates the first snapshot.
        session.inhibitor_change("InhibitorAdded");
        session.send(initial.method_return().append1(false));
        let refresh = session.next_call("IsInhibited");
        session.clock_ms.store(9600, Ordering::Release);
        session.send(refresh.method_return().append1(true));
        let inhibited = session.receive();
        assert_eq!(inhibited.inhibition, Some(Inhibited), "{inhibited:?}");
        assert_eq!(inhibited.activity, None, "{inhibited:?}");
        assert_eq!(inhibited.observed_at, start + Duration::from_millis(9600));
        apply(inhibited);

        session.clock_ms.store(10200, Ordering::Release);
        session.send(watch.method_return().append1(8u32));
        let ready_update = session.receive();
        assert_eq!(
            ready_update.activity,
            Some(measured(ActivityState::Unknown))
        );
        assert_eq!(ready_update.inhibition, None);
        apply(ready_update);
    });
}

#[test]
fn malformed_signals_during_refresh_preserve_input_and_inhibition() {
    let start = Instant::now();
    with_private_session(start, |session| {
        session.startup();
        let pending = session.refresh();
        let stranger = Connection::new_address(session.daemon.address()).unwrap();
        let malformed = Message::new_signal(
            GNOME_IDLE_MONITOR_PATH,
            GNOME_IDLE_MONITOR_INTERFACE,
            "WatchFired",
        )
        .unwrap()
        .append1(7i32);
        stranger.channel().send(malformed).unwrap();
        // Round trip before sending valid input from the real watch owner.
        stranger
            .request_name("org.example.Barrier", false, false, true)
            .unwrap();
        session.send(
            Message::new_signal("/org/gnome/SessionManager", MANAGER, "InhibitorRemoved")
                .unwrap()
                .append1(1i32),
        );
        session.wake_screen();
        let wake = session.receive();
        assert_eq!(wake.wake, Some(WakeEvent::WakeRequested), "{wake:?}");
        assert!(!session.gate.maintained().allowed);

        session.clock_ms.store(100, Ordering::Release);
        session.fire(7);
        let input = session.receive();
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput), "{input:?}");
        assert_eq!(input.activity, Some(measured(ActivityState::Active)));
        assert_eq!(input.inhibition, None);
        assert!(!session.gate.can_blank(start + Duration::from_millis(100)));
        let rearm = session.request_input();
        session.send(rearm.method_return().append1(8u32));

        session.clock_ms.store(200, Ordering::Release);
        session.send(pending.method_return().append1(false));
        let release = session.receive();
        assert_eq!(release.inhibition, Some(Clear));
        let at = start + Duration::from_millis(200);
        assert_eq!(
            session.gate.maintained().contributions[0]
                .diagnostics
                .last_release_at,
            Some(at)
        );
        assert!(!session.gate.can_blank(at + Duration::from_secs(9)));
        assert!(session.gate.can_blank(at + Duration::from_secs(10)));
    });
}

#[test]
fn ready_watch_precedes_pending_inhibition_and_provider_wakes() {
    let start = Instant::now();
    with_private_bus(start, |session| {
        let (watch, initial) = session.initial_calls();
        session.send(watch.method_return().append1(7u32));
        session.wake_screen();
        let activity = session.receive();
        assert_eq!(activity.activity, Some(ready()), "{activity:?}");
        assert_eq!(activity.inhibition, None);
        assert_eq!(activity.observed_at, start);
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));

        session.clock_ms.store(500, Ordering::Release);
        session.send(initial.method_return().append1(true));
        let snapshot = session.receive();
        assert_eq!(snapshot.activity, Some(measured(ActivityState::Unknown)));
        assert_eq!(snapshot.wake, None);
        assert_eq!(snapshot.inhibition, Some(Inhibited));
        assert_eq!(snapshot.observed_at, start + Duration::from_millis(500));
    });
}

#[test]
fn fresh_input_does_not_postpone_a_validated_inhibition_snapshot() {
    let History { events, .. } = run(
        true,
        [script(
            &[true],
            [
                provider(SAVER, "WakeUpScreen"),
                Step::NextInput(1),
                Step::NextInput(IDLE),
                Step::NextInput(2),
                Step::Quiet,
            ],
        )],
    );
    let changes: Vec<_> = events
        .iter()
        .skip(1)
        .map(|u| (u.inhibition.clone(), u.wake))
        .collect();
    assert_eq!(
        changes,
        [
            (None, Some(WakeEvent::WakeRequested)),
            (Some(Inhibited), None),
            (None, Some(WakeEvent::IndependentInput)),
            (None, None),
            (None, Some(WakeEvent::IndependentInput)),
        ]
    );
}

pub(crate) fn reconnect_with_pending_inhibition(
    start: Instant,
    mut apply: impl FnMut(AdapterUpdate),
) {
    with_private_session(start, |session| {
        session.startup().into_iter().for_each(&mut apply);
        apply(session.restart());
        let (watch, query) = session.initial_calls();
        session.clock_ms.store(9600, Ordering::Release);
        session.send(watch.method_return().append1(8u32));
        let update = session.receive();
        assert_eq!(
            update.activity,
            Some(measured(ActivityState::Unknown)),
            "{update:?}"
        );
        assert_eq!(update.inhibition, None, "{update:?}");
        assert_eq!(update.observed_at, start + Duration::from_millis(9600));
        apply(update);

        // A pending initial lookup alone reports no inhibitor change. The
        // engine can still measure and reach its deadline during recovery.
        let done = session.query(Arc::default());
        let sample = session.next_call("GetIdletime");
        session.send(sample.method_return().append1(9600u64));
        assert_eq!(completion(done), PullOutcome::Updated);
        let reading = session.receive();
        assert_eq!(
            reading.activity,
            Some(measured(ActivityState::LastActiveAt(start)))
        );
        apply(reading);

        session.clock_ms.store(10200, Ordering::Release);
        session.send(query.method_return().append1(true));
        let status = session.receive();
        assert_eq!(status.inhibition, Some(Inhibited));
        assert_eq!(status.activity, None);
        assert_eq!(status.wake, None);
        apply(status);
    });
}

fn completion(done: mpsc::Receiver<PullOutcome>) -> PullOutcome {
    done.recv_timeout(Duration::from_secs(5)).unwrap()
}

#[test]
fn ordinary_burst_consumes_one_input_watch_until_idle_and_never_samples() {
    let start = Instant::now();
    with_private_bus(start, |s| {
        let (watch, initial) = s.initial_calls();
        s.send(watch.method_return().append1(7u32));
        s.send(initial.method_return().append1(false));
        assert_eq!(s.receive().activity, Some(ready()));
        assert_eq!(s.receive().inhibition, Some(Clear));
        s.clock_ms.store(300, Ordering::Release);
        s.fire(7);
        let input = s.receive();
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput));
        assert_eq!(
            input.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::Active,
                mode: ObservationMode::Push
            })
        );
        for _ in 0..100 {
            s.fire(7);
        }
        // A round trip on the same connection exposes any unexpected registration or read.
        s.clock_ms.store(12000, Ordering::Release);
        let refresh = s.refresh();
        s.send(refresh.method_return().append1(false));
        assert_eq!(s.receive().inhibition, Some(Clear));
        s.fire(IDLE);
        let idle = s.receive();
        assert_eq!(idle.wake, None);
        assert_eq!(
            idle.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::LastActiveAt(start + Duration::from_secs(2)),
                mode: ObservationMode::Push
            })
        );
        let next = s.next_call("AddUserActiveWatch");
        s.send(next.method_return().append1(8u32));
        s.fire(8);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        s.refresh();
    });
}

#[test]
fn release_before_first_measurement_reuses_the_live_watch_without_input() {
    with_private_session(Instant::now(), |s| {
        s.startup();
        let refresh = s.refresh();
        s.send(refresh.method_return().append1(false));
        let release = s.receive();
        assert_eq!(release.activity, Some(ready()));
        assert_eq!(release.inhibition, Some(Clear));
        assert_eq!(release.wake, None);
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        s.refresh();
    });
}

#[test]
fn release_during_measurement_rearm_skips_the_read_but_keeps_the_watch() {
    with_private_session(Instant::now(), |s| {
        s.startup();
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        let done = s.query(Arc::default());
        let registration = s.next_call("AddUserActiveWatch");
        let refresh = s.refresh();
        s.send(refresh.method_return().append1(false));
        let release = s.receive();
        assert_eq!(release.inhibition, Some(Clear));
        assert_eq!(release.wake, None);
        assert_eq!(completion(done), PullOutcome::Unchanged);
        s.send(registration.method_return().append1(8u32));
        s.fire(8);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        s.refresh();
    });
}

#[test]
fn input_and_validated_release_each_supersede_a_pending_sample_in_either_order() {
    let start = Instant::now();
    for input_first in [true, false] {
        with_private_session(start, |s| {
            s.startup();
            let done = s.query(Arc::default());
            let get = s.next_call("GetIdletime");
            let refresh = s.refresh();
            s.clock_ms.store(600, Ordering::Release);
            if input_first {
                s.fire(7);
                assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
            }
            // Mutter reset the counter. The snapshot still needs owner validation.
            s.send(get.method_return().append1(0u64));
            s.send(refresh.method_return().append1(false));
            let release = s.receive();
            assert_eq!(release.inhibition, Some(Clear));
            assert_eq!(release.wake, None);
            assert!(s.gate.maintained().contributions[0]
                .diagnostics
                .last_release_at
                .is_some());
            assert_eq!(completion(done), PullOutcome::Unchanged);
            if input_first {
                let next = s.next_call("AddUserActiveWatch");
                s.send(next.method_return().append1(8u32));
            } else {
                assert_eq!(release.activity, Some(ready()));
                s.fire(7);
                assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
            }
            s.refresh();
        });
    }
}

#[test]
fn successful_pull_survives_release_and_cancelled_and_superseded_replies_do_not_publish() {
    let start = Instant::now();
    with_private_session(start, |s| {
        s.startup();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = s.query(cancel.clone());
        let old = s.next_call("GetIdletime");
        cancel.store(true, Ordering::Release);
        s.send(old.method_return().append1(0u64));
        assert_eq!(completion(cancelled), PullOutcome::Cancelled);
        let done = s.query(Arc::default());
        let stale = s.next_call("GetIdletime");
        s.fire(7);
        assert_eq!(s.receive().activity, Some(measured(ActivityState::Active)));
        s.send(stale.method_return().append1(0u64));
        assert_eq!(completion(done), PullOutcome::Unchanged);
        let done = s.query(Arc::default());
        let rearm = s.next_call("AddUserActiveWatch");
        s.send(rearm.method_return().append1(8u32));
        let read = s.next_call("GetIdletime");
        s.clock_ms.store(6000, Ordering::Release);
        s.send(read.method_return().append1(4000u64));
        assert_eq!(completion(done), PullOutcome::Updated);
        let at = start + Duration::from_secs(2);
        let sample = s.receive();
        assert_eq!(
            sample.activity,
            Some(measured(ActivityState::LastActiveAt(at)))
        );
        assert_eq!(sample.wake, None);
        let pending = s.query(Arc::default());
        let late = s.next_call("GetIdletime");
        let refresh = s.refresh();
        s.send(refresh.method_return().append1(false));
        let release = s.receive();
        assert_eq!(
            release.activity,
            Some(ActivityObservation::Available {
                mode: ObservationMode::Push,
                state: ActivityState::LastActiveAt(at)
            })
        );
        assert_eq!(release.inhibition, Some(Clear));
        assert_eq!(release.wake, None);
        s.send(late.method_return().append1(0u64));
        assert_eq!(completion(pending), PullOutcome::Unchanged);
        s.wake_screen();
        assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
    });
}

#[test]
fn two_consecutive_bad_measurements_withdraw_only_the_reading_and_success_recovers() {
    let start = Instant::now();
    with_private_session(start, |s| {
        s.startup();
        s.clock_ms.store(5000, Ordering::Release);
        for (ok, withdraw) in [
            (true, false),
            (false, false),
            (true, false),
            (false, false),
            (false, true),
            (false, false),
            (false, false),
            (true, false),
        ] {
            let done = s.query(Arc::default());
            let call = s.next_call("GetIdletime");
            if ok {
                s.send(call.method_return().append1(1000u64));
                assert_eq!(completion(done), PullOutcome::Updated);
                assert_eq!(
                    s.receive().activity,
                    Some(measured(ActivityState::LastActiveAt(
                        start + Duration::from_secs(4)
                    )))
                );
            } else {
                s.send(call.method_return().append1(false));
                assert_eq!(completion(done), PullOutcome::Failed);
                if withdraw {
                    let u = s.receive();
                    assert_eq!(u.activity, Some(measured(ActivityState::Unknown)));
                    assert_eq!(u.inhibition, None);
                    assert_eq!(u.wake, None);
                }
                s.wake_screen();
                assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
            }
            assert!(s.push.is_available());
            assert!(!s.gate.maintained().allowed);
        }
    });
}

#[test]
fn registration_failure_retries_both_watches_without_resetting_inhibition() {
    for stage in ["idle", "input", "rearm", "rejected"] {
        with_private_bus(Instant::now(), |s| {
            let idle = s.next_call("AddIdleWatch");
            let initial = s.next_call("IsInhibited");
            s.send(initial.method_return().append1(true));
            assert_eq!(s.receive().inhibition, Some(Inhibited));
            if stage == "idle" {
                s.send(idle.method_return().append1(0u32));
            } else {
                s.send(idle.method_return().append1(IDLE));
                let watch = s.next_call("AddUserActiveWatch");
                match stage {
                    "input" => s.send(watch.method_return().append1(0u32)),
                    "rejected" => s.send(
                        watch.error(&"org.freedesktop.DBus.Error.Failed".into(), c"rejected"),
                    ),
                    _ => {
                        s.send(watch.method_return().append1(7u32));
                        assert_eq!(s.receive().activity, Some(measured(ActivityState::Unknown)));
                        s.fire(7);
                        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
                        let watch = s.request_input();
                        s.send(watch.method_return().append1(0u32));
                    }
                }
                let remove = s.next_call("RemoveWatch");
                assert_eq!(remove.read1::<u32>().unwrap(), IDLE);
                s.send(remove.method_return());
            }
            let loss = s.receive();
            assert!(matches!(
                loss.activity,
                Some(ActivityObservation::Unavailable(_))
            ));
            assert_eq!(loss.inhibition, None);
            s.clock_ms.store(2000, Ordering::Release);
            s.wake_screen();
            assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
            PrivateSession::register_idle(&s.service);
            let retry = s.next_call("AddUserActiveWatch");
            s.send(retry.method_return().append1(9u32));
            let ready = s.receive();
            assert_eq!(ready.activity, Some(measured(ActivityState::Unknown)));
            assert_eq!(ready.wake, None);
            assert!(!s.gate.maintained().allowed);
        });
    }
}

#[test]
fn engine_drives_bounded_measurements_even_after_inhibited_owner_loss() {
    use crate::session::activity::{Activity, ActivityCapabilities};
    use crate::session::inactivity::{InactivityDecision, InactivityEngine};
    let start = Instant::now();
    with_private_session(start, |s| {
        let mut facade = Activity::new([(
            SourceId::Gnome,
            ActivityCapabilities {
                push: Some(s.push.clone()),
                pull: s.pull.clone(),
            },
        )]);
        let mut engine = InactivityEngine::new(INTERVAL, start);
        for update in s.startup() {
            facade.apply(&update);
        }
        s.service.release_name(MANAGER).unwrap();
        let loss = s.receive();
        assert!(matches!(loss.inhibition, Some(Unavailable(_))));
        facade.apply(&loss);
        assert!(facade.evaluate(start).needs_pull);
        engine.observe_evaluation(&facade.evaluate(start));
        engine.observe_inhibition(false);
        for ms in [5000u64, 7500, 8750, 9750] {
            let at = start + Duration::from_millis(ms);
            assert_eq!(engine.time_until_action(start), Some(at - start));
            s.clock_ms.store(ms, Ordering::Release);
            assert_eq!(
                engine.observe_time(at, || panic!("early gate")),
                InactivityDecision::NoOp
            );
            assert!(engine.activity_requests().query_pending);
            facade.query();
            let get = s.next_call("GetIdletime");
            s.send(get.method_return().append1(ms));
            let sample = loop {
                let next = s.receive();
                if next.inhibition != Some(Absent) {
                    break next;
                }
                // Retries still find no manager. Only a clear snapshot can end sampling.
                facade.apply(&next);
                assert!(facade.evaluate(at).needs_pull);
            };
            assert_eq!(
                sample.activity,
                Some(measured(ActivityState::LastActiveAt(start)))
            );
            facade.apply(&sample);
            // The next signal is a barrier after publication and completion.
            s.wake_screen();
            assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
            assert_eq!(
                facade.take_query_result().unwrap()[&SourceId::Gnome],
                PullOutcome::Updated
            );
            engine.complete_activity_query(at, |now| facade.evaluate(now));
        }
        assert_eq!(
            engine.observe_time(start + INTERVAL, || true),
            InactivityDecision::BlankNow
        );
        s.service.request_name(MANAGER, false, false, true).unwrap();
        let recovery = s.next_call("IsInhibited");
        s.send(recovery.method_return().append1(false));
        let clear = s.receive();
        assert_eq!(clear.inhibition, Some(Clear));
        facade.apply(&clear);
        assert!(!facade.evaluate(start + INTERVAL).needs_pull);
    });
}

#[test]
fn failed_measurement_rearm_publishes_loss_before_completing_the_pull() {
    with_private_session(Instant::now(), |s| {
        s.startup();
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        let done = s.query(Arc::default());
        let registration = s.next_call("AddUserActiveWatch");
        let (resume, wait) = mpsc::channel();
        s.pause.send(wait).unwrap();
        s.send(registration.method_return().append1(0u32));
        assert!(matches!(
            s.receive().activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        let during_publish = done.try_recv();
        resume.send(()).unwrap();
        assert_eq!(during_publish, Err(mpsc::TryRecvError::Empty));
        assert_eq!(completion(done), PullOutcome::Failed);
    });
}

#[test]
fn disconnect_completes_the_outstanding_measurement_after_publishing_loss() {
    with_private_session(Instant::now(), |s| {
        s.startup();
        let done = s.query(Arc::default());
        s.next_call("GetIdletime");
        let (resume, wait) = mpsc::channel();
        s.pause.send(wait).unwrap();
        s.daemon.stop_daemon();
        let loss = s.receive();
        assert!(matches!(
            loss.activity,
            Some(ActivityObservation::Unavailable(_))
        ));
        assert!(matches!(loss.inhibition, Some(Unavailable(_))));
        let during_publish = done.try_recv();
        resume.send(()).unwrap();
        assert_eq!(during_publish, Err(mpsc::TryRecvError::Empty));
        assert_eq!(completion(done), PullOutcome::Failed);
    });
}

#[test]
fn idle_during_initial_input_registration_keeps_its_receipt_time() {
    let start = Instant::now();
    with_private_bus(start, |s| {
        let (watch, initial) = s.initial_calls();
        s.clock_ms.store(11000, Ordering::Release);
        s.fire(IDLE);
        s.wake_screen();
        assert_eq!(s.receive().wake, Some(WakeEvent::WakeRequested));
        s.clock_ms.store(12000, Ordering::Release);
        s.send(watch.method_return().append1(7u32));
        let ready = s.receive();
        assert_eq!(
            ready.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::LastActiveAt(start + Duration::from_secs(1)),
                mode: ObservationMode::Push
            })
        );
        assert_eq!(ready.wake, None);
        s.send(initial.method_return().append1(false));
        assert_eq!(s.receive().inhibition, Some(Clear));
        s.fire(7);
        assert_eq!(s.receive().wake, Some(WakeEvent::IndependentInput));
        s.refresh();
    });
}

pub(crate) mod runtime;
