//! Step the real GNOME worker from runner tests. Each positive bus wait is a
//! barrier: the worker has drained queued replies and published its updates.
use super::*;
use crate::inhibition::PushInhibition;

pub(crate) const IDLE_WATCH: u32 = IDLE;

pub(crate) enum Event {
    Tick,
    Input,
    Idle,
    ProviderWake,
    Manager(Option<bool>),
    HoldRearm,
    Rearmed(u32),
    BeginRelease,
    ConfirmRelease,
    Measurement(Option<u64>),
    Disconnect,
    Reconnect(bool),
    OldInput,
}

#[derive(Default, Debug)]
pub(crate) struct Calls {
    pub idle: Vec<u64>,
    pub arms: Vec<Instant>,
    pub reads: Vec<Instant>,
    pub refreshes: usize,
    pub removed: Vec<u32>,
    pub retry: bool,
}

pub(crate) struct Driver {
    events: mpsc::Sender<(Instant, Event)>,
    waits: mpsc::Receiver<Calls>,
    pub calls: Calls,
}

impl Driver {
    pub fn wait(&mut self) {
        let calls = self
            .waits
            .recv_timeout(Duration::from_secs(5))
            .expect("GNOME worker did not reach next wait");
        self.calls.idle.extend(calls.idle);
        self.calls.arms.extend(calls.arms);
        self.calls.reads.extend(calls.reads);
        self.calls.refreshes += calls.refreshes;
        self.calls.removed.extend(calls.removed);
        self.calls.retry = calls.retry;
    }

    pub fn step(&mut self, at: Instant, event: Event) {
        self.events.send((at, event)).unwrap();
        self.wait();
    }
}

struct Source {
    gnome: GnomeSource,
    start: Instant,
    manager: Option<bool>,
    events: mpsc::Receiver<(Instant, Event)>,
    waits: mpsc::Sender<Calls>,
}

pub(crate) fn source(start: Instant, manager: Option<bool>) -> (Box<dyn SourceAdapter>, Driver) {
    let (events, rx) = mpsc::channel();
    let (tx, waits) = mpsc::channel();
    let source = Source {
        gnome: GnomeSource::new(true, true),
        start,
        manager,
        events: rx,
        waits: tx,
    };
    (
        Box::new(source),
        Driver {
            events,
            waits,
            calls: Calls::default(),
        },
    )
}

impl SourceAdapter for Source {
    fn id(&self) -> SourceId {
        self.gnome.id()
    }
    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        self.gnome.push_activity()
    }
    fn pull_activity(&self) -> Option<Arc<dyn PullActivity>> {
        self.gnome.pull_activity()
    }
    fn push_inhibition(&self) -> Option<Arc<dyn PushInhibition>> {
        self.gnome.push_inhibition()
    }

    fn run(self: Box<Self>, updates: UpdateSender, stop: &AtomicBool) {
        let clock = Cell::new(self.start);
        let manager = Cell::new(self.manager);
        let owner = Cell::new(MUTTER);
        self.gnome.run_with(
            stop,
            || {
                let mut script = script(&[], []);
                script.manager = manager.get().map(|_| SESSION.into());
                script.mutter = Some(owner.get().into());
                Ok(RuntimeBus {
                    bus: Bus {
                        script,
                        clock: &clock,
                        stop,
                        next_watch: 0,
                        activity: true,
                        matches: vec![],
                    },
                    source: &self,
                    manager: manager.get(),
                    calls: Calls::default(),
                    arm: None,
                    read: None,
                    release: None,
                    serial: 0,
                    hold_rearm: false,
                    input: None,
                })
            },
            |stop| {
                let Some((at, event)) = self.wait(
                    Calls {
                        retry: true,
                        ..Default::default()
                    },
                    stop,
                ) else {
                    return;
                };
                let Event::Reconnect(inhibited) = event else {
                    panic!("expected reconnect")
                };
                clock.set(at);
                owner.set(":1.20");
                manager.set(Some(inhibited));
            },
            || clock.get(),
            Some(updates.as_ref()),
            |update| updates.send(update).unwrap(),
        );
    }
}

impl Source {
    fn wait(&self, calls: Calls, stop: &AtomicBool) -> Option<(Instant, Event)> {
        if self.waits.send(calls).is_ok() {
            if let Ok(step) = self.events.recv() {
                return Some(step);
            }
        }
        stop.store(true, Ordering::Release);
        None
    }
}

struct RuntimeBus<'a> {
    bus: Bus<'a>,
    source: &'a Source,
    manager: Option<bool>,
    calls: Calls,
    serial: u32,
    hold_rearm: bool,
    input: Option<u32>,
    arm: Option<PendingCall>,
    read: Option<PendingCall>,
    release: Option<PendingCall>,
}

impl RuntimeBus<'_> {
    fn pending(&mut self) -> PendingCall {
        self.serial += 1;
        PendingCall::scripted(self.serial, self.bus.clock.get() + Duration::from_secs(2))
    }

    fn manager_change(&mut self, next: Option<bool>) -> Step {
        let previous = self.manager;
        self.manager = next;
        self.bus.script.manager = next.map(|_| SESSION.into());
        match (previous, next) {
            (Some(_), None) => owner(MANAGER, SESSION, ""),
            (None, Some(_)) => owner(MANAGER, "", SESSION),
            (Some(_), Some(true)) => change(SESSION, "InhibitorAdded"),
            (Some(_), Some(false)) => change(SESSION, "InhibitorRemoved"),
            (None, None) => panic!("missing SessionManager"),
        }
    }
}

impl SessionBusClient for RuntimeBus<'_> {
    fn is_connected(&self) -> bool {
        self.bus.is_connected()
    }
    fn name_has_owner(&mut self, name: &str) -> Result<bool, SessionBusError> {
        self.bus.name_has_owner(name)
    }
    fn add_signal_match(&mut self, rule: BusSignalMatch<'_>) -> Result<(), SessionBusError> {
        self.bus.add_signal_match(rule)
    }
    fn call_method(&mut self, call: BusMethodCall<'_>) -> Result<BusReply, SessionBusError> {
        self.bus.call_method(call)
    }

    fn start_call(&mut self, call: BusMethodCall<'_>) -> Result<BusCall, SessionBusError> {
        match call.member {
            "AddIdleWatch" => {
                let [BusValue::U64(ms)] = call.body.as_slice() else {
                    panic!()
                };
                self.calls.idle.push(*ms);
                return Ok(BusCall::Ready(BusReply::new(vec![BusValue::U32(IDLE)])));
            }
            "AddUserActiveWatch" => {
                self.calls.arms.push(self.bus.clock.get());
                if std::mem::take(&mut self.hold_rearm) {
                    let pending = self.pending();
                    self.arm = Some(pending);
                    return Ok(BusCall::Pending(pending));
                }
                let reply = self.bus.call_method(call)?;
                self.input = Some(reply.single_u32()?);
                return Ok(BusCall::Ready(reply));
            }
            "GetIdletime" => {
                assert!(self.input.is_some(), "uncovered measurement");
                self.calls.reads.push(self.bus.clock.get());
                let pending = self.pending();
                assert!(self.read.replace(pending).is_none());
                return Ok(BusCall::Pending(pending));
            }
            "IsInhibited" => {
                self.calls.refreshes += 1;
                if let Some(pending) = self.release {
                    return Ok(BusCall::Pending(pending));
                }
                self.bus.script.readings.push_back(self.manager.unwrap());
            }
            "RemoveWatch" => {
                let [BusValue::U32(id)] = call.body.as_slice() else {
                    panic!()
                };
                self.calls.removed.push(*id);
            }
            _ => {}
        }
        self.bus.start_call(call)
    }

    fn next_event(
        &mut self,
        timeout: Duration,
        pending: &[Option<PendingCall>],
    ) -> Result<Option<BusEvent>, SessionBusError> {
        if timeout.is_zero() || !self.is_connected() {
            return Ok(None);
        }
        let Some((at, event)) = self
            .source
            .wait(std::mem::take(&mut self.calls), self.bus.stop)
        else {
            return Ok(None);
        };
        assert!(at >= self.bus.clock.get());
        self.bus.clock.set(at);
        let sender = self.bus.script.mutter.as_deref().unwrap();
        let reply = |call: PendingCall, value: BusValue| {
            pending
                .contains(&Some(call))
                .then(|| BusEvent::Reply(call, Ok(BusReply::new(vec![value]))))
        };
        let step = match event {
            Event::Tick => return Ok(None),
            Event::Input => {
                let Some(id) = self.input.take() else {
                    return Ok(None);
                };
                input(sender, id)
            }
            Event::OldInput => input(MUTTER, 1),
            Event::Idle => input(sender, IDLE),
            Event::ProviderWake => provider(SAVER, "WakeUpScreen"),
            Event::Manager(next) => self.manager_change(next),
            Event::HoldRearm => {
                self.hold_rearm = true;
                return Ok(None);
            }
            Event::Rearmed(id) => {
                if id != 0 {
                    self.bus.next_watch = id;
                    self.input = Some(id);
                }
                return Ok(reply(self.arm.take().unwrap(), BusValue::U32(id)));
            }
            Event::BeginRelease => {
                self.release = Some(self.pending());
                self.manager_change(Some(false))
            }
            Event::ConfirmRelease => {
                return Ok(reply(self.release.take().unwrap(), BusValue::Bool(false)))
            }
            Event::Measurement(ms) => {
                return Ok(reply(
                    self.read.take().unwrap(),
                    ms.map_or(BusValue::Bool(false), BusValue::U64),
                ))
            }
            Event::Disconnect => {
                self.bus.script.disconnected = true;
                return Err(SessionBusError::Transport("scripted disconnect".into()));
            }
            Event::Reconnect(_) => panic!("expected retry"),
        };
        let Step::Signal(signal) = step else {
            unreachable!()
        };
        Ok(Some(BusEvent::Signal(signal)))
    }

    fn process(&mut self, _: Duration) -> Result<Option<BusSignal>, SessionBusError> {
        unreachable!("worker multiplexes signals and replies")
    }
}
