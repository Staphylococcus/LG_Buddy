//! The activity side of the GNOME worker. Translate facade requests and
//! confirmed GNOME transitions into watch and measurement operations.
use super::mutter::{Firing, IdleRead, Mutter, RetiredWatches};
use super::source::ActivityHandle;
use super::state::{GnomeState, Observation};
use super::{
    gnome_service_status_from_session_bus, reason, GnomeSourceError, Subscriptions,
    TrustedScreenSaverSignals, ACTIVITY_SIGNALS, GNOME_BUS_PROCESS_INTERVAL,
    GNOME_IDLE_MONITOR_NAME, GNOME_REQUIRED_SERVICES_REASON, GNOME_SCREEN_SAVER_NAME,
    GNOME_SHELL_NAME, RETRY,
};
use crate::session::activity::ActivityState;
use crate::session_bus::{
    parse_name_owner_changed_signal, BusReply, BusSignal, PendingCall, SessionBusClient,
    SessionBusError, DBUS_SERVICE_NAME,
};
use crate::sources::desktop::{PullOutcome, PullRequest, UpdateSink};
use std::sync::mpsc::TrySendError;
use std::time::Instant;

pub(super) struct Activity<'a> {
    handle: &'a ActivityHandle,
    pub(super) screen_saver: Option<TrustedScreenSaverSignals>,
    subscriptions: Subscriptions,
    retry: Instant,
    monitor: Option<Mutter>,
    retired: RetiredWatches,
    // Idle can arrive before the first input registration completes.
    initial: Option<ActivityState>,
    rearm: bool,
    query: Option<Query>,
}

impl<'a> Activity<'a> {
    pub(super) fn new(handle: &'a ActivityHandle, now: Instant) -> Self {
        Self {
            handle,
            screen_saver: None,
            subscriptions: Subscriptions(ACTIVITY_SIGNALS.into_iter()),
            retry: now,
            monitor: None,
            retired: RetiredWatches::default(),
            initial: None,
            rearm: false,
            query: None,
        }
    }

    fn connect(&mut self, bus: &mut impl SessionBusClient) -> Result<(), GnomeSourceError> {
        self.subscriptions
            .install(bus)
            .map_err(|err| GnomeSourceError::Failed(reason(err)))?;
        if !gnome_service_status_from_session_bus(bus).can_start() {
            return Err(GnomeSourceError::Unavailable(
                GNOME_REQUIRED_SERVICES_REASON,
            ));
        }
        // Keep the original ScreenSaver subscription across Mutter retries.
        if self.screen_saver.is_none() {
            self.screen_saver = Some(TrustedScreenSaverSignals::resolve(bus)?);
        }
        self.monitor = Some(Mutter::connect(bus, self.handle.interval())?);
        self.initial = Some(ActivityState::Unknown);
        Ok(())
    }

    pub(super) fn start_due(
        &mut self,
        bus: &mut impl SessionBusClient,
        needs_pull: bool,
        now: &impl Fn() -> Instant,
    ) -> Option<Observation> {
        if self.monitor.is_none() {
            if now() < self.retry {
                return None;
            }
            if let Err(err) = self.connect(bus) {
                return self.loss(bus, now(), err);
            }
        }
        self.accept_requests(needs_pull);

        let scheduled = self.input_deadline().is_some_and(|from| now() >= from);
        let measuring = self.query.as_mut().filter(|q| q.read.is_none());
        let monitor = self.monitor.as_mut().expect("connected Mutter");
        if self.initial.is_some() || self.rearm || scheduled || measuring.is_some() {
            if let Err(err) = monitor.ensure_watches(bus) {
                return self.loss(bus, now(), err);
            }
            self.rearm = false;
        }
        if monitor.armed() {
            if let Some(query) = measuring {
                query.read = Some(monitor.measure(bus, now));
            }
        }
        self.take_ready()
    }

    fn accept_requests(&mut self, needs_pull: bool) {
        if let Some(request) = self.handle.take_query() {
            self.finish(PullOutcome::Cancelled);
            self.query = Some(Query {
                request,
                read: None,
                retry: None,
            });
        }
        if !needs_pull
            || self
                .query
                .as_ref()
                .is_some_and(|q| q.request.is_cancelled())
        {
            self.finish(PullOutcome::Unchanged);
        }
    }

    // Use this same condition for scheduling and for the final pre-wait
    // deadline check. A live or pending watch already covers the request.
    pub(super) fn input_deadline(&self) -> Option<Instant> {
        if self.monitor.as_ref()?.can_arm() {
            self.handle.input_from()
        } else {
            None
        }
    }

    fn take_ready(&mut self) -> Option<Observation> {
        if !self.monitor.as_ref()?.armed() {
            return None;
        }
        self.initial
            .take()
            .map(|state| Observation::Watch(Ok(state)))
    }

    pub(super) fn released(&mut self) {
        self.rearm = true;
        self.finish(PullOutcome::Unchanged);
    }

    pub(super) fn signal(
        &mut self,
        bus: &mut impl SessionBusClient,
        signal: &BusSignal,
        at: Instant,
    ) -> Option<Observation> {
        if let Some(wake) = self.screen_saver.as_mut().and_then(|s| s.wake(signal)) {
            return Some(Observation::Wake(wake));
        }
        let firing = self
            .monitor
            .as_mut()
            .map_or(Ok(None), |m| m.observe(signal));
        let observation = match firing {
            Err(err) => self.loss(bus, at, err),
            Ok(Some(Firing::Input)) => {
                self.handle.received_input(at);
                Some(Observation::Input)
            }
            Ok(Some(Firing::Idle(interval))) => {
                let reading = ActivityState::LastActiveAt(at - interval);
                if let Some(initial) = &mut self.initial {
                    *initial = reading;
                    return None;
                }
                self.rearm = true;
                Some(Observation::Watch(Ok(reading)))
            }
            _ => None,
        };
        // A replacement retires the old owner before scheduling the new one.
        if bus.is_connected() {
            self.ownership(signal, at);
        }
        observation
    }

    fn ownership(&mut self, signal: &BusSignal, at: Instant) {
        if signal.sender.as_deref() == Some(DBUS_SERVICE_NAME) {
            if let Some(change) = parse_name_owner_changed_signal(signal) {
                if change.new_owner.is_none() {
                    self.retired.owner_gone(&change.name);
                } else if self.monitor.is_none()
                    && matches!(
                        change.name.as_str(),
                        GNOME_IDLE_MONITOR_NAME | GNOME_SCREEN_SAVER_NAME | GNOME_SHELL_NAME
                    )
                {
                    self.retry = at;
                }
            }
        }
    }

    fn loss(
        &mut self,
        bus: &mut impl SessionBusClient,
        at: Instant,
        err: GnomeSourceError,
    ) -> Option<Observation> {
        if let Some(monitor) = self.monitor.take() {
            if bus.is_connected() {
                self.retired.retire(bus, monitor);
            }
        }
        self.retry = at + RETRY;
        bus.is_connected()
            .then(|| Observation::Watch(Err(reason(err))))
    }

    fn registration(&self) -> Option<PendingCall> {
        self.monitor.as_ref()?.registration()
    }

    fn registered(
        &mut self,
        reply: Result<BusReply, SessionBusError>,
    ) -> Result<Option<Observation>, GnomeSourceError> {
        self.monitor
            .as_mut()
            .expect("pending registration")
            .registered(reply)?;
        Ok(self.take_ready())
    }

    pub(super) fn pending(&self, calls: &mut Vec<Option<PendingCall>>, connected: bool) {
        // After EOF only the current registration can give meaning to a
        // buffered WatchFired. Never poll reads or cleanup during this drain.
        calls.push(self.registration());
        if !connected {
            return;
        }
        if let Some(IdleRead::Pending(call)) = self.query.as_ref().and_then(|q| q.read.as_ref()) {
            calls.push(Some(*call));
        }
        calls.extend(self.retired.pending().map(Some));
    }

    pub(super) fn reply(
        &mut self,
        bus: &mut impl SessionBusClient,
        call: PendingCall,
        result: Result<BusReply, SessionBusError>,
        at: Instant,
    ) -> Option<Observation> {
        if Some(call) == self.registration() {
            // Buffer the ID for a queued firing, but never announce readiness after EOF.
            return match self.registered(result) {
                Ok(ready) => ready.filter(|_| bus.is_connected()),
                Err(err) => self.loss(bus, at, err),
            };
        }
        if !bus.is_connected() {
            return None;
        }
        if let Some(query) = &mut self.query {
            if matches!(query.read, Some(IdleRead::Pending(read)) if call == read) {
                query.read = Some(IdleRead::received(at, result));
                return None;
            }
        }
        self.retired.reply(bus, call, result);
        None
    }

    pub(super) fn finish(&mut self, outcome: PullOutcome) {
        if let Some(query) = self.query.take() {
            query.request.complete(outcome);
        }
    }

    pub(super) fn publication_due(&self) -> Option<Instant> {
        let q = self.query.as_ref()?;
        match q.read {
            Some(IdleRead::Received { at, .. }) => Some(q.retry.unwrap_or(at)),
            _ => None,
        }
    }

    pub(super) fn commit(
        &mut self,
        state: &mut GnomeState,
        now: Instant,
        sink: Option<&dyn UpdateSink>,
    ) {
        if let Some(outcome) = self.query.as_mut().and_then(|q| q.commit(state, now, sink)) {
            self.finish(outcome);
        }
    }
}

struct Query {
    request: PullRequest,
    read: Option<IdleRead>,
    retry: Option<Instant>,
}

impl Query {
    // Commit the reading and failure count only after queue acceptance.
    // While full, newer observations and cancellation can supersede this pull.
    fn commit(
        &mut self,
        state: &mut GnomeState,
        now: Instant,
        sink: Option<&dyn UpdateSink>,
    ) -> Option<PullOutcome> {
        let IdleRead::Received { at, last } = self.read.as_ref()? else {
            return None;
        };
        if self.request.is_cancelled() {
            return Some(PullOutcome::Cancelled);
        }
        let mut next = state.clone();
        if let Some(update) = next.measurement(*at, *last) {
            let sink = sink.expect("activity measurement sink");
            match sink.try_send_pull(&self.request, update) {
                Ok(true) => {}
                Ok(false) => return Some(PullOutcome::Cancelled),
                Err(TrySendError::Disconnected(_)) => return Some(PullOutcome::Failed),
                Err(TrySendError::Full(_)) => {
                    self.retry = Some(now + GNOME_BUS_PROCESS_INTERVAL);
                    return None;
                }
            }
        }
        *state = next;
        Some(if last.is_some() {
            PullOutcome::Updated
        } else {
            PullOutcome::Failed
        })
    }
}
