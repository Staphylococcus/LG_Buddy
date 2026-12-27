use super::*;
use crate::inhibition::InhibitionStatus::{self, Absent, Clear, Inhibited, Unavailable};
use crate::inhibition::{Inhibition, InhibitionCapabilities};
use crate::session::activity::{ActivityObservation, ActivityState, ObservationMode, WakeEvent};
use crate::session_bus::BusReply;
use crate::sources::desktop::{AdapterUpdate, SourceAdapter, SourceId};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const MANAGER: &str = "org.gnome.SessionManager";
const MUTTER: &str = ":1.10";
const SAVER: &str = ":1.11";
const SESSION: &str = ":1.12";

enum Step {
    Signal(BusSignal),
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
    mutter: Option<String>,
    manager: Option<String>,
    readings: VecDeque<bool>,
    events: VecDeque<Step>,
}

fn script(readings: &[bool], events: impl IntoIterator<Item = Step>) -> Script {
    Script {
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

    fn process(&mut self, _: Duration) -> Result<Option<BusSignal>, SessionBusError> {
        self.clock.set(self.clock.get() + Duration::from_millis(10));
        match self.script.events.pop_front() {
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
            Some(Step::Quiet) => Ok(None),
            Some(Step::Disconnect) => Err(SessionBusError::Transport("disconnected".into())),
            None => {
                assert!(self.script.readings.is_empty(), "missed a refresh");
                self.stop.store(true, Ordering::SeqCst);
                Ok(None)
            }
        }
    }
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
    let config =
        crate::config::parse_config("tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\n")
            .unwrap();
    let mut gate = Inhibition::from_capabilities(
        &config,
        Duration::from_secs(10),
        [(
            SourceId::Gnome,
            InhibitionCapabilities {
                push: Some(manager.clone()),
                pull: None,
            },
        )],
    );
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
    assert_eq!(events[0].inhibition, Some(Inhibited));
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
        events[1].observed_at - events[0].observed_at,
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
    assert_eq!(events.len(), 5);
    assert_eq!(events[0].inhibition, Some(Inhibited));
    assert_eq!(events[1].wake, Some(WakeEvent::IndependentInput));
    assert!(matches!(
        events[2].activity,
        Some(ActivityObservation::Unavailable(_))
    ));
    assert!(matches!(events[2].inhibition, Some(Unavailable(_))));
    assert_eq!(events[3].activity, Some(ready()));
    assert_eq!(events[3].inhibition, Some(Clear));
    assert_eq!(events[4].wake, Some(WakeEvent::IndependentInput));
    assert!(events[1].observed_at < events[4].observed_at);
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

fn check_method_disconnect(interrupted: &str) {
    use crate::session_bus::{DbusSessionBusClient, PrivateDbusDaemon, SessionBusClient};
    use dbus::{blocking::Connection, Message};
    use std::sync::mpsc;

    let mut daemon = PrivateDbusDaemon::start().unwrap();
    let service = Connection::new_address(daemon.address()).unwrap();
    for name in [
        GNOME_SHELL_NAME,
        GNOME_SCREEN_SAVER_NAME,
        GNOME_IDLE_MONITOR_NAME,
        MANAGER,
    ] {
        service.request_name(name, false, false, true).unwrap();
    }
    let client = DbusSessionBusClient::new_address(daemon.address()).unwrap();
    let mut client = Some(Box::new(client) as Box<dyn SessionBusClient + Send>);
    let (ready_tx, started) = mpsc::channel();
    let stop = AtomicBool::new(false);
    let mut events = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let next_call = |member: &str| loop {
                let msg = service
                    .channel()
                    .blocking_pop_message(Duration::from_secs(5))
                    .unwrap()
                    .expect("expected GNOME method call");
                if msg.msg_type() == dbus::MessageType::MethodCall {
                    assert_eq!(msg.member().unwrap().to_string(), member);
                    break msg;
                }
            };
            let send = |msg| {
                service.channel().send(msg).unwrap();
                service.channel().flush();
            };
            let fire = || {
                send(
                    Message::new_signal(
                        GNOME_IDLE_MONITOR_PATH,
                        GNOME_IDLE_MONITOR_INTERFACE,
                        "WatchFired",
                    )
                    .unwrap()
                    .append1(7u32),
                )
            };
            send(
                next_call("AddUserActiveWatch")
                    .method_return()
                    .append1(7u32),
            );
            send(next_call("IsInhibited").method_return().append1(true));
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            if interrupted == "IsInhibited" {
                send(
                    Message::new_signal("/org/gnome/SessionManager", MANAGER, "InhibitorRemoved")
                        .unwrap()
                        .append1(dbus::Path::new("/inhibitor/1").unwrap()),
                );
                next_call(interrupted);
                // The input reaches the bus while the worker waits for the reply.
                fire();
                // Round trip on the same connection before stopping the daemon.
                service
                    .request_name("org.example.Barrier", false, false, true)
                    .unwrap();
            } else {
                fire();
                next_call(interrupted);
            }
            daemon.stop_daemon();
        });
        GnomeSource::new(true, true).run_with(
            &stop,
            || Ok(client.take().unwrap()),
            |stop| stop.store(true, Ordering::Release),
            Instant::now,
            |update| {
                if events.is_empty() {
                    ready_tx.send(()).unwrap();
                }
                events.push(update);
            },
        );
    });
    assert_eq!(events[0].activity, Some(ready()));
    assert_eq!(events[0].inhibition, Some(Inhibited));
    assert_eq!(events.len(), 3, "{events:#?}");
    assert_eq!(events[1].wake, Some(WakeEvent::IndependentInput));
    assert!(matches!(
        events[2].activity,
        Some(ActivityObservation::Unavailable(_))
    ));
    assert!(matches!(events[2].inhibition, Some(Unavailable(_))));
}
