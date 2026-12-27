//! SessionManager protocol and the standalone inhibition-only entry point.
//! The GNOME worker dispatches all signals, including those queued during a read.

use super::super::{wait_for_retry, AdapterUpdate};
use super::{reason, state::ManagerReading, GnomeSource, Subscriptions, RETRY};
use crate::inhibition::{
    InhibitionEvaluation, InhibitionState, InhibitionStatus, PushInhibition, PushInhibitionAdapter,
};
use crate::session_bus::{
    get_name_owner, name_owner_call, new_session_bus_client, parse_name_owner_changed_signal,
    BusCall, BusMethodCall, BusReply, BusSignal, BusSignalMatch, BusValue, PendingCall,
    SessionBusClient, SessionBusError, DBUS_SERVICE_NAME,
};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SERVICE: &str = "org.gnome.SessionManager";
const PATH: &str = "/org/gnome/SessionManager";
const IDLE_FLAG: u32 = 8;
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

pub struct GnomeInhibition {
    state: Mutex<InhibitionState>,
}

impl Default for GnomeInhibition {
    fn default() -> Self {
        Self {
            state: Mutex::new(InhibitionState::new("gnome-session-manager")),
        }
    }
}

impl PushInhibitionAdapter for GnomeInhibition {
    fn run(&self, stop: &AtomicBool) {
        GnomeSource::new(false, true).run_with(
            stop,
            new_session_bus_client,
            wait_for_retry,
            Instant::now,
            None,
            |update| self.apply(update),
        );
        self.state
            .lock()
            .expect("GNOME inhibition state")
            .unavailable("inhibition monitoring stopped");
    }

    fn evaluate(&self) -> InhibitionEvaluation {
        self.state
            .lock()
            .expect("GNOME inhibition state")
            .evaluate()
    }
}

impl PushInhibition for GnomeInhibition {
    fn is_available(&self) -> bool {
        matches!(
            self.evaluate().diagnostics.status,
            InhibitionStatus::Clear | InhibitionStatus::Inhibited
        )
    }
}

impl GnomeInhibition {
    fn apply(&self, update: AdapterUpdate) {
        let mut state = self.state.lock().expect("GNOME inhibition state");
        match update.inhibition {
            Some(InhibitionStatus::Unavailable(reason)) => state.unavailable(reason),
            Some(InhibitionStatus::Absent) => state.absent(),
            Some(InhibitionStatus::Clear) => state.observe(false, update.observed_at),
            Some(InhibitionStatus::Inhibited) => state.observe(true, update.observed_at),
            None => {}
        }
    }
}

fn subscriptions() -> [BusSignalMatch<'static>; 2] {
    ["InhibitorAdded", "InhibitorRemoved"].map(|member| BusSignalMatch {
        sender: None,
        path: Some(PATH),
        interface: Some(SERVICE),
        member: Some(member),
    })
}

/// Service discovery, retries and snapshot consistency stay local to
/// SessionManager. Only a confirmed snapshot can change the activity mode.
pub(super) struct Monitor {
    subscriptions: Subscriptions,
    session: Option<SessionManager>,
    next: Option<Instant>,
}

impl Monitor {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            subscriptions: Subscriptions(subscriptions().into_iter()),
            session: None,
            next: Some(now),
        }
    }

    fn failure(&mut self, at: Instant, status: ManagerReading) -> ManagerReading {
        self.session = None;
        self.next = Some(at + RETRY);
        status
    }

    pub(super) fn start_due(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Option<ManagerReading> {
        if self.next.is_none_or(|due| now() < due)
            || self.session.as_ref().is_some_and(|s| !s.idle())
        {
            return None;
        }
        self.next = None;
        let result = self.refresh(bus, now);
        result.err().map(|status| self.failure(now(), status))
    }

    fn refresh(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Result<(), ManagerReading> {
        let unavailable = |err| ManagerReading::Unavailable(reason(err));
        self.subscriptions.install(bus).map_err(unavailable)?;
        if self.session.is_none() {
            self.session = SessionManager::connect(bus).map_err(unavailable)?;
        }
        self.session
            .as_mut()
            .ok_or(ManagerReading::Absent)?
            .read(bus, now)
            .map_err(unavailable)
    }

    pub(super) fn signal(&mut self, signal: &BusSignal, at: Instant) -> Option<ManagerReading> {
        let mut loss = None;
        if let Some(session) = &mut self.session {
            match session.needs_refresh(signal) {
                Ok(true) => self.next = Some(at),
                Ok(false) => {}
                Err(err) => loss = Some(self.failure(at, ManagerReading::Unavailable(reason(err)))),
            }
        }
        // A replacement is both a loss and an acquisition.
        if self.session.is_none()
            && signal.sender.as_deref() == Some(DBUS_SERVICE_NAME)
            && parse_name_owner_changed_signal(signal)
                .is_some_and(|change| change.name == SERVICE && change.new_owner.is_some())
        {
            self.next = Some(at);
        }
        loss
    }

    pub(super) fn pending(&self) -> Option<PendingCall> {
        self.session.as_ref()?.pending_call()
    }

    pub(super) fn reply(
        &mut self,
        bus: &mut impl SessionBusClient,
        result: Result<BusReply, SessionBusError>,
        at: Instant,
    ) -> Option<ManagerReading> {
        let session = self.session.as_mut()?;
        result
            .and_then(|reply| session.reply(bus, reply, at))
            .err()
            .map(|err| self.failure(at, ManagerReading::Unavailable(reason(err))))
    }

    pub(super) fn draining(&self) -> bool {
        self.session.as_ref().is_some_and(SessionManager::draining)
    }

    pub(super) fn reconciling_change(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(SessionManager::reconciling_change)
    }

    pub(super) fn settle(&mut self, at: Instant) -> Option<Snapshot> {
        let snapshot = self.session.as_mut()?.take_snapshot(self.next.is_some())?;
        self.next = Some(at + RECONCILE_INTERVAL);
        Some(snapshot)
    }
}

struct SessionManager {
    owner: String,
    refresh: Refresh,
    change_pending: bool,
}

enum Refresh {
    Idle,
    Reading(PendingCall),
    Validating(PendingCall, Snapshot),
    Draining(Snapshot),
}

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    pub(super) observed_at: Instant,
    pub(super) inhibited: bool,
}

impl SessionManager {
    fn connect(bus: &mut impl SessionBusClient) -> Result<Option<Self>, SessionBusError> {
        if !bus.name_has_owner(SERVICE)? {
            return Ok(None);
        }
        Ok(Some(Self {
            owner: get_name_owner(bus, SERVICE)?,
            refresh: Refresh::Idle,
            change_pending: false,
        }))
    }

    fn idle(&self) -> bool {
        matches!(self.refresh, Refresh::Idle)
    }

    fn pending_call(&self) -> Option<PendingCall> {
        match self.refresh {
            Refresh::Reading(call) | Refresh::Validating(call, _) => Some(call),
            _ => None,
        }
    }

    fn draining(&self) -> bool {
        matches!(self.refresh, Refresh::Draining(_))
    }

    // A lookup in flight is not a transition. A change signal or a
    // snapshot awaiting validation must settle before a concurrent idle read.
    fn reconciling_change(&self) -> bool {
        self.change_pending
            || matches!(self.refresh, Refresh::Validating(..) | Refresh::Draining(_))
    }

    fn take_snapshot(&mut self, dirty: bool) -> Option<Snapshot> {
        if let Refresh::Draining(snapshot) = self.refresh {
            self.refresh = Refresh::Idle;
            self.change_pending = dirty;
            (!dirty).then_some(snapshot)
        } else {
            None
        }
    }

    fn read(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Result<(), SessionBusError> {
        let call = BusMethodCall::new(&self.owner, PATH, SERVICE, "IsInhibited")
            .with_body(vec![BusValue::U32(IDLE_FLAG)]);
        match bus.start_call(call)? {
            BusCall::Ready(reply) => self.validate(bus, reply, now())?,
            BusCall::Pending(call) => self.refresh = Refresh::Reading(call),
        }
        Ok(())
    }

    fn reply(
        &mut self,
        bus: &mut impl SessionBusClient,
        reply: BusReply,
        at: Instant,
    ) -> Result<(), SessionBusError> {
        match self.refresh {
            Refresh::Reading(_) => self.validate(bus, reply, at),
            Refresh::Validating(_, snapshot) => self.confirm(reply, snapshot),
            _ => unreachable!("only a pending request can receive a reply"),
        }
    }

    fn validate(
        &mut self,
        bus: &mut impl SessionBusClient,
        reply: BusReply,
        observed_at: Instant,
    ) -> Result<(), SessionBusError> {
        let snapshot = Snapshot {
            observed_at,
            inhibited: reply.single_bool()?,
        };
        match bus.start_call(name_owner_call(SERVICE))? {
            BusCall::Ready(current) => self.confirm(current, snapshot)?,
            BusCall::Pending(call) => self.refresh = Refresh::Validating(call, snapshot),
        }
        Ok(())
    }

    fn confirm(&mut self, current: BusReply, snapshot: Snapshot) -> Result<(), SessionBusError> {
        if current.single_string()? != self.owner {
            return Err(owner_changed());
        }
        self.refresh = Refresh::Draining(snapshot);
        Ok(())
    }

    fn needs_refresh(&mut self, signal: &BusSignal) -> Result<bool, SessionBusError> {
        let refresh = changed(signal, &self.owner)?;
        self.change_pending |= refresh;
        Ok(refresh)
    }
}

fn owner_changed() -> SessionBusError {
    SessionBusError::Transport("GNOME SessionManager owner changed".into())
}

fn changed(signal: &BusSignal, owner: &str) -> Result<bool, SessionBusError> {
    if signal.sender.as_deref() == Some(DBUS_SERVICE_NAME) {
        if let Some(change) = parse_name_owner_changed_signal(signal) {
            // A previous owner's loss may have been queued before we resolved this one.
            if change.name == SERVICE
                && change.old_owner.as_deref() == Some(owner)
                && change.new_owner.as_deref() != Some(owner)
            {
                return Err(owner_changed());
            }
        }
    }
    Ok(signal.sender.as_deref() == Some(owner)
        && signal.path == PATH
        && signal.interface == SERVICE
        && matches!(
            signal.member.as_str(),
            "InhibitorAdded" | "InhibitorRemoved"
        )
        && matches!(signal.body.as_slice(), [BusValue::ObjectPath(_)]))
}

#[cfg(test)]
mod tests {
    use super::super::GNOME_BUS_PROCESS_INTERVAL;
    use super::*;
    use crate::inhibition::InhibitionStatus;
    use crate::session_bus::{BusReply, DBUS_INTERFACE, DBUS_OBJECT_PATH};
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering;

    const OWNER: &str = ":1.42";

    struct FakeBus<'a> {
        adapter: &'a GnomeInhibition,
        stop: &'a AtomicBool,
        present: bool,
        owner: &'static str,
        replies: VecDeque<Result<bool, SessionBusError>>,
        signals: VecDeque<Option<BusSignal>>,
        subscriptions: usize,
        queries: Vec<InhibitionEvaluation>,
        stop_on_query: bool,
        polls_before_stop: usize,
        clock: std::rc::Rc<Cell<Instant>>,
    }

    impl<'a> FakeBus<'a> {
        fn new(adapter: &'a GnomeInhibition, stop: &'a AtomicBool, values: &[bool]) -> Self {
            Self {
                adapter,
                stop,
                present: true,
                owner: OWNER,
                replies: values.iter().copied().map(Ok).collect(),
                signals: VecDeque::new(),
                subscriptions: 0,
                queries: Vec::new(),
                stop_on_query: false,
                polls_before_stop: 1,
                clock: std::rc::Rc::new(Cell::new(Instant::now())),
            }
        }

        fn run(&mut self) {
            let stop = self.stop;
            let adapter = self.adapter;
            let time = self.clock.clone();
            let mut bus = Some(self);
            GnomeSource::new(false, true).run_with(
                stop,
                || Ok(bus.take().unwrap()),
                |_| panic!("unexpected disconnect"),
                || time.get(),
                None,
                |update| adapter.apply(update),
            );
        }
    }

    impl SessionBusClient for &mut FakeBus<'_> {
        fn name_has_owner(&mut self, name: &str) -> Result<bool, SessionBusError> {
            assert_eq!(
                name, SERVICE,
                "inhibition must not require activity services"
            );
            assert_eq!(self.subscriptions, 3, "subscribe before discovery");
            Ok(self.present)
        }

        fn add_signal_match(&mut self, _: BusSignalMatch<'_>) -> Result<(), SessionBusError> {
            self.subscriptions += 1;
            Ok(())
        }

        fn call_method(&mut self, call: BusMethodCall<'_>) -> Result<BusReply, SessionBusError> {
            match call.member {
                "IsInhibited" => {
                    assert_eq!(call.destination, OWNER);
                    assert_eq!(call.path, PATH);
                    assert_eq!(call.interface, SERVICE);
                    assert_eq!(call.body, [BusValue::U32(8)]);
                    self.queries.push(self.adapter.evaluate());
                    if self.stop_on_query {
                        self.stop.store(true, Ordering::SeqCst);
                    }
                    self.replies
                        .pop_front()
                        .expect("unexpected query")
                        .map(|value| BusReply::new(vec![BusValue::Bool(value)]))
                }
                "GetNameOwner" => {
                    let owner = if self.queries.is_empty() {
                        OWNER
                    } else {
                        self.owner
                    };
                    Ok(BusReply::new(vec![BusValue::String(owner.into())]))
                }
                member => panic!("unexpected method: {member}"),
            }
        }

        fn process(&mut self, timeout: Duration) -> Result<Option<BusSignal>, SessionBusError> {
            if timeout == GNOME_BUS_PROCESS_INTERVAL && self.signals.is_empty() {
                self.clock.set(self.clock.get() + RECONCILE_INTERVAL);
                self.polls_before_stop -= 1;
                if self.polls_before_stop == 0 {
                    self.stop.store(true, Ordering::SeqCst);
                }
            }
            Ok(self.signals.pop_front().flatten())
        }
    }

    fn inhibitor_changed(owner: &str, member: &str) -> BusSignal {
        BusSignal::new(PATH, SERVICE, member)
            .with_sender(owner)
            .with_body(vec![BusValue::ObjectPath("/inhibitor/1".into())])
    }

    fn owner_change(old: &str, new: &str) -> BusSignal {
        BusSignal::new(DBUS_OBJECT_PATH, DBUS_INTERFACE, "NameOwnerChanged")
            .with_sender(DBUS_SERVICE_NAME)
            .with_body(vec![
                BusValue::String(SERVICE.into()),
                BusValue::String(old.into()),
                BusValue::String(new.into()),
            ])
    }

    #[test]
    fn subscribes_before_startup_snapshot_and_retains_quiet_inhibition() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[true]);
        bus.run();
        assert_eq!(bus.queries.len(), 1);
        assert_eq!(
            adapter.evaluate().diagnostics.status,
            InhibitionStatus::Inhibited
        );
        assert!(!adapter.evaluate().allowed);
    }

    #[test]
    fn periodic_reads_reconcile_missed_additions_and_removals() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        // The source changes without sending any notification.
        let mut bus = FakeBus::new(&adapter, &stop, &[false, true, false]);
        bus.polls_before_stop = 3;
        bus.run();
        assert_eq!(bus.queries.len(), 3);
        assert!(bus.queries[0].allowed);
        assert_eq!(bus.queries[1].diagnostics.status, InhibitionStatus::Clear);
        assert!(bus.queries[1].allowed);
        assert_eq!(
            bus.queries[2].diagnostics.status,
            InhibitionStatus::Inhibited
        );
        assert!(!bus.queries[2].allowed);
        assert!(adapter.evaluate().allowed);
        assert!(adapter.evaluate().diagnostics.last_release_at.is_some());
    }

    #[test]
    fn changes_during_snapshot_are_requeried_before_publishing() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[false, true]);
        let before = adapter.evaluate();
        bus.signals
            .extend([Some(inhibitor_changed(OWNER, "InhibitorAdded")), None]);
        bus.run();
        assert_eq!(bus.queries, [before.clone(), before]);
        assert_eq!(
            adapter.evaluate().diagnostics.status,
            InhibitionStatus::Inhibited
        );
        assert_eq!(adapter.evaluate().diagnostics.last_release_at, None);
    }

    #[test]
    fn refresh_retains_the_last_known_value_until_a_result_arrives() {
        for inhibited in [false, true] {
            let adapter = GnomeInhibition::default();
            adapter
                .state
                .lock()
                .unwrap()
                .observe(inhibited, Instant::now());
            let before = adapter.evaluate();
            let stop = AtomicBool::new(false);
            let mut bus = FakeBus::new(&adapter, &stop, &[!inhibited]);
            bus.run();
            assert_eq!(bus.queries, [before]);
            assert_eq!(adapter.evaluate().allowed, inhibited);
        }
    }

    #[test]
    fn only_the_last_inhibitor_ending_records_a_release() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[true, true, false, false]);
        bus.polls_before_stop = 4;
        bus.run();
        assert_eq!(bus.queries.len(), 4);
        for before in &bus.queries[1..3] {
            assert!(!before.allowed);
            assert_eq!(before.diagnostics.last_release_at, None);
        }
        let release = bus.queries[3].diagnostics.last_release_at.unwrap();
        assert!(adapter.evaluate().allowed);
        assert_eq!(
            adapter.evaluate().diagnostics.last_release_at,
            Some(release)
        );
    }

    #[test]
    fn absence_drops_any_previous_inhibition_contribution() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[]);
        bus.present = false;
        bus.run();
        assert!(adapter.evaluate().allowed);
        assert_eq!(
            adapter.evaluate().diagnostics.status,
            InhibitionStatus::Absent
        );
        adapter.state.lock().unwrap().observe(true, Instant::now());
        stop.store(false, Ordering::SeqCst);
        let mut bus = FakeBus::new(&adapter, &stop, &[]);
        bus.present = false;
        bus.run();
        assert!(adapter.evaluate().allowed);
        assert_eq!(adapter.evaluate().diagnostics.last_release_at, None);
    }

    #[test]
    fn validates_owners_and_ignores_delayed_or_unrelated_signals() {
        assert!(changed(&inhibitor_changed(OWNER, "InhibitorRemoved"), OWNER).unwrap());
        assert!(!changed(&inhibitor_changed(":1.41", "InhibitorRemoved"), OWNER).unwrap());
        assert!(!changed(&inhibitor_changed(OWNER, "ActiveChanged"), OWNER).unwrap());
        let mut signal = inhibitor_changed(OWNER, "InhibitorAdded");
        signal.body.clear();
        assert!(!changed(&signal, OWNER).unwrap());
        assert!(changed(&owner_change(OWNER, ""), OWNER).is_err());
        assert!(changed(&owner_change(OWNER, ":1.43"), OWNER).is_err());
        assert!(!changed(&owner_change("", OWNER), OWNER).unwrap());
        assert!(!changed(&owner_change(OWNER, "").with_sender(":1.99"), OWNER).unwrap());
    }

    #[test]
    fn queued_loss_of_a_previous_owner_preserves_the_current_reading() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[true]);
        // These notifications were queued before GetNameOwner resolved OWNER.
        bus.signals.extend([
            Some(owner_change(":1.41", "")),
            Some(owner_change("", OWNER)),
            None,
        ]);
        bus.run();
        assert_eq!(bus.queries.len(), 1);
        assert_eq!(
            adapter.evaluate().diagnostics.status,
            InhibitionStatus::Inhibited
        );
        assert!(!adapter.evaluate().allowed);
    }

    #[test]
    fn owner_replacement_during_query_rejects_the_old_reply() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[true]);
        bus.owner = ":1.43";
        bus.run();
        assert!(matches!(
            adapter.evaluate().diagnostics.status,
            InhibitionStatus::Unavailable(_)
        ));
        assert!(adapter.evaluate().allowed);
        assert_eq!(adapter.evaluate().diagnostics.observed_at, None);
    }

    #[test]
    fn read_failure_and_cancellation_do_not_publish_a_result() {
        let adapter = GnomeInhibition::default();
        let stop = AtomicBool::new(false);
        let mut bus = FakeBus::new(&adapter, &stop, &[]);
        bus.replies
            .push_back(Err(SessionBusError::Transport("read failed".into())));
        bus.run();
        assert!(matches!(
            adapter.evaluate().diagnostics.status,
            InhibitionStatus::Unavailable(_)
        ));
        assert!(adapter.evaluate().allowed);
        stop.store(false, Ordering::SeqCst);
        let mut bus = FakeBus::new(&adapter, &stop, &[true]);
        bus.stop_on_query = true;
        bus.run();
        assert!(adapter.evaluate().allowed);
        assert_eq!(adapter.evaluate().diagnostics.observed_at, None);
    }
}
