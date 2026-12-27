use super::*;
use crate::inhibition::InhibitionStatus::{self, Absent, Clear, Inhibited, Unavailable};
use crate::inhibition::{Inhibition, InhibitionCapabilities};
use crate::session::activity::{ActivityObservation, ActivityState, ObservationMode, WakeEvent};
use crate::session_bus::{BusReply, DbusSessionBusClient, PrivateDbusDaemon};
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
    disconnected: bool,
    step_duration: Duration,
    mutter: Option<String>,
    manager: Option<String>,
    readings: VecDeque<bool>,
    events: VecDeque<Step>,
}

fn script(readings: &[bool], events: impl IntoIterator<Item = Step>) -> Script {
    Script {
        disconnected: false,
        step_duration: Duration::from_millis(10),
        mutter: Some(MUTTER.into()),
        manager: (!readings.is_empty()).then(|| SESSION.into()),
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
                    MANAGER => self.script.manager.as_deref().unwrap(),
                    _ => panic!("unexpected owner lookup {name}"),
                };
                BusValue::String(owner.to_owned())
            }
            "AddUserActiveWatch" => {
                assert!(self.activity);
                assert!(self.matches.iter().any(|m| m == "WatchFired"));
                assert_eq!(Some(call.destination), self.script.mutter.as_deref());
                self.next_watch += 1;
                BusValue::U32(self.next_watch)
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

    fn process(&mut self, timeout: Duration) -> Result<Option<BusSignal>, SessionBusError> {
        // A nonblocking drain only sees events already in the queue.
        let step = match self.script.events.front() {
            Some(Step::NextInput(_)) if timeout.is_zero() => return Ok(None),
            Some(Step::NextInput(id)) => {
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
            Some(Step::NextInput(_)) => unreachable!(),
            Some(Step::Quiet) => Ok(None),
            Some(Step::Disconnect) => {
                self.script.disconnected = true;
                Err(SessionBusError::Transport("disconnected".into()))
            }
            None if self.script.disconnected => Ok(None),
            None => {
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
                input(MUTTER, 2),
                provider(SAVER, "WakeUpScreen"),
                change(SESSION, "InhibitorRemoved"),
                Quiet,
            ],
        )],
    );
    assert_eq!(events[0].activity, Some(ready()));
    assert_eq!(events[0].inhibition, None);
    assert_eq!(events[1].activity, None);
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
        Some(events[0].observed_at + Duration::from_millis(100))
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
    assert_eq!(ready_after.activity, Some(ready()));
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
    assert_eq!(ready_after.activity, Some(ready()));
    assert_eq!(recovery.inhibition, Some(Clear));
    assert_eq!(last_release, None);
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
                input(MUTTER, 2),
                owner(MANAGER, "", ":1.22"),
                Quiet,
                input(MUTTER, 3),
            ],
        );
        bus.manager = None;
        let History {
            events,
            last_release,
        } = run(true, [bus]);
        assert_eq!(events[0].activity, Some(ready()));
        assert!(events[1..].iter().all(|u| u.activity.is_none()));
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
    let activity: Vec<_> = events.iter().filter_map(|u| u.activity.clone()).collect();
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
pub(crate) fn through_lock_grace(start: Instant, publish: impl FnMut(AdapterUpdate)) {
    let stop = AtomicBool::new(false);
    let clock = Cell::new(start);
    let mut steps = vec![
        Step::Quiet,
        change(SESSION, "InhibitorAdded"),
        Step::Quiet,
        input(MUTTER, 1),
        change(SESSION, "InhibitorRemoved"),
        Step::Quiet,
    ];
    // Keep changing inhibition beyond a whole queue of updates. Losing an
    // inhibited owner and recovering clear must preserve the release at 50ms.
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
    steps.push(input(MUTTER, 2));
    let mut sequence = Some(script(&readings, steps));
    GnomeSource::new(true, true).run_with(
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
        publish,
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

struct PrivateSession {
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
        assert_eq!(inhibition.activity, None);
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
        let watch = session.next_call("AddUserActiveWatch");
        session.send(watch.method_return().append1(7u32));
        let initial = session.next_call("IsInhibited");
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
    with_prepared_bus(start, |_| {}, test);
}

fn with_prepared_bus(
    start: Instant,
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
        let mut session = PrivateSession {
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
                |update| {
                    let resume = pauses.try_recv().ok();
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
        let watch = session.next_call("AddUserActiveWatch");
        let initial = session.next_call("IsInhibited");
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
        assert_eq!(activity.activity, Some(ready()));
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
            session.fire(7);
            session.next_call(interrupted);
        }
        session.daemon.stop_daemon();
        let input = session.receive();
        assert_eq!(input.wake, Some(WakeEvent::IndependentInput), "{input:?}");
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
        let rearm = session.next_call("AddUserActiveWatch");
        session.send(rearm.method_return().append1(8u32));
        session.clock_ms.store(1200, Ordering::Release);
        session.send(pending.method_return().append1(false));
        let release = session.receive();
        assert_eq!(release.inhibition, Some(Clear));
        apply(release);
        session.clock_ms.store(1300, Ordering::Release);
        session.fire(8);
        apply(session.receive());
        session.send(
            session
                .next_call("AddUserActiveWatch")
                .method_return()
                .append1(9u32),
        );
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
        let rearm = session.next_call("AddUserActiveWatch");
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
        let rearm = session.next_call("AddUserActiveWatch");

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
        session.send(
            session
                .next_call("AddUserActiveWatch")
                .method_return()
                .append1(9u32),
        );

        assert!(!session.gate.can_blank(at + Duration::from_millis(9999)));
        assert!(session.gate.can_blank(at + Duration::from_secs(10)));
    });
}

#[test]
fn a_pending_rearm_does_not_block_a_new_refresh_or_drop_inhibition_on_failure() {
    with_private_session(Instant::now(), |session| {
        session.startup();
        session.fire(7);
        let rearm = session.next_call("AddUserActiveWatch");
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));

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
        let rearm = session.next_call("AddUserActiveWatch");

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
        assert_eq!(session.receive().activity, Some(ready()));
        session.fire(7);
        session.wake_screen();
        assert_eq!(session.receive().wake, Some(WakeEvent::WakeRequested));
        session.fire(8);
        assert_eq!(session.receive().wake, Some(WakeEvent::IndependentInput));
        session.send(
            session
                .next_call("AddUserActiveWatch")
                .method_return()
                .append1(9u32),
        );
        assert!(!session.gate.maintained().allowed);
    });
}

// Drive the real worker through transport loss and a new connection. Keep
// Mutter pending until the runner has checked the automatic blank deadline.
pub(crate) fn reconnect_with_pending_watch(start: Instant, mut apply: impl FnMut(AdapterUpdate)) {
    with_private_session(start, |session| {
        session.startup().into_iter().for_each(&mut apply);
        apply(session.restart());
        let watch = session.next_call("AddUserActiveWatch");
        let initial = session.next_call("IsInhibited");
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
        assert_eq!(ready_update.activity, Some(ready()));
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
        assert_eq!(input.activity, None);
        assert_eq!(input.inhibition, None);
        assert!(!session.gate.can_blank(start + Duration::from_millis(100)));
        let rearm = session.next_call("AddUserActiveWatch");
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
        let watch = session.next_call("AddUserActiveWatch");
        let initial = session.next_call("IsInhibited");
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
        assert_eq!(snapshot.activity, None);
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
        let watch = session.next_call("AddUserActiveWatch");
        let query = session.next_call("IsInhibited");
        session.clock_ms.store(9600, Ordering::Release);
        session.send(watch.method_return().append1(8u32));
        let update = session.receive();
        assert_eq!(update.activity, Some(ready()), "{update:?}");
        assert_eq!(update.inhibition, None, "{update:?}");
        assert_eq!(update.observed_at, start + Duration::from_millis(9600));
        apply(update);

        session.clock_ms.store(10200, Ordering::Release);
        session.send(query.method_return().append1(true));
        let status = session.receive();
        assert_eq!(status.inhibition, Some(Inhibited));
        assert_eq!(status.activity, None);
        assert_eq!(status.wake, None);
        apply(status);
    });
}
