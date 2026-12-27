//! Mutter protocol and the requests that the GNOME worker services between bus events.
use super::state::Observation;
use super::{
    GnomeSourceError, GNOME_IDLE_MONITOR_INTERFACE, GNOME_IDLE_MONITOR_NAME,
    GNOME_IDLE_MONITOR_PATH,
};
use crate::config::DEFAULT_IDLE_TIMEOUT;
use crate::session::activity::{ActivityState, PullActivity, PushActivity};
use crate::session_bus::{
    get_name_owner, parse_name_owner_changed_signal, BusCall, BusMethodCall, BusReply, BusSignal,
    BusValue, PendingCall, SessionBusClient, SessionBusError, DBUS_SERVICE_NAME,
};
use crate::sources::desktop::{PullOutcome, PullRequest};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};

pub(super) const DEFAULT_INTERVAL: Duration = Duration::from_secs(DEFAULT_IDLE_TIMEOUT);

#[derive(Default)]
pub(super) struct ActivityHandle {
    available: AtomicBool,
    requests: Mutex<Requests>,
}

#[derive(Default)]
struct Requests {
    interval: Option<Duration>,
    input_from: Option<Instant>,
    query: Option<PullRequest>,
}

impl PushActivity for ActivityHandle {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn set_idle_interval(&self, interval: Duration) {
        self.requests.lock().unwrap().interval = Some(interval);
    }

    fn watch_next_input(&self, at: Instant) {
        self.requests.lock().unwrap().input_from = Some(at);
    }

    fn cancel_input_watch(&self) {
        self.requests.lock().unwrap().input_from = None;
    }
}

impl PullActivity for ActivityHandle {
    fn is_available(&self) -> bool {
        PushActivity::is_available(self)
    }

    fn query(&self, request: PullRequest) {
        let mut requests = self.requests.lock().unwrap();
        if !self.available.load(Ordering::Acquire) {
            request.complete(PullOutcome::Failed);
        } else if let Some(old) = requests.query.replace(request) {
            old.complete(PullOutcome::Cancelled);
        }
    }
}

impl ActivityHandle {
    pub(super) fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::Release);
    }

    pub(super) fn fail_queued_query(&self) {
        if let Some(request) = self.take_query() {
            request.complete(PullOutcome::Failed);
        }
    }

    pub(super) fn interval(&self) -> Duration {
        self.requests
            .lock()
            .unwrap()
            .interval
            .unwrap_or(DEFAULT_INTERVAL)
    }

    pub(super) fn input_from(&self) -> Option<Instant> {
        self.requests.lock().unwrap().input_from
    }

    fn received_input(&self, at: Instant) {
        let mut requests = self.requests.lock().unwrap();
        if requests.input_from.is_some_and(|from| at >= from) {
            requests.input_from = None;
        }
    }

    fn take_query(&self) -> Option<PullRequest> {
        self.requests.lock().unwrap().query.take()
    }
}

/// The probe and the worker install the same pair, targeting one unique owner.
/// The idle watch persists. Only the input watch can be consumed.
pub(super) struct Watches {
    pub(super) owner: String,
    interval: Duration,
    idle: Option<u32>,
    input: Option<u32>,
}

pub(super) enum Firing {
    Input,
    Idle(Duration),
}

impl Watches {
    pub(super) fn resolve(
        bus: &mut impl SessionBusClient,
        interval: Duration,
    ) -> Result<Self, GnomeSourceError> {
        let owner = get_name_owner(bus, GNOME_IDLE_MONITOR_NAME).map_err(|err| {
            GnomeSourceError::Failed(format!("failed to resolve Mutter IdleMonitor owner: {err}"))
        })?;
        Ok(Self {
            owner,
            interval,
            idle: None,
            input: None,
        })
    }

    fn method<'a>(owner: &'a str, member: &'static str) -> BusMethodCall<'a> {
        BusMethodCall::new(
            owner,
            GNOME_IDLE_MONITOR_PATH,
            GNOME_IDLE_MONITOR_INTERFACE,
            member,
        )
    }

    pub(super) fn registration(&self) -> Option<BusMethodCall<'_>> {
        if self.idle.is_none() {
            Some(
                Self::method(&self.owner, "AddIdleWatch")
                    .with_body(vec![BusValue::U64(self.interval.as_millis() as u64)]),
            )
        } else if self.input.is_none() {
            Some(Self::method(&self.owner, "AddUserActiveWatch"))
        } else {
            None
        }
    }

    pub(super) fn registration_id(
        reply: Result<BusReply, SessionBusError>,
    ) -> Result<u32, GnomeSourceError> {
        let id = reply.and_then(|r| r.single_u32()).map_err(watch_error)?;
        if id == 0 {
            return Err(GnomeSourceError::Failed(
                "Mutter returned a zero watch ID".into(),
            ));
        }
        Ok(id)
    }

    pub(super) fn accept(
        &mut self,
        reply: Result<BusReply, SessionBusError>,
    ) -> Result<(), GnomeSourceError> {
        let id = Self::registration_id(reply)?;
        if self.idle.is_none() {
            self.idle = Some(id);
        } else {
            self.input = Some(id);
        }
        Ok(())
    }

    pub(super) fn idle_time(&self) -> BusMethodCall<'_> {
        Self::method(&self.owner, "GetIdletime")
    }

    pub(super) fn removal(owner: &str, id: u32) -> BusMethodCall<'_> {
        Self::method(owner, "RemoveWatch").with_body(vec![BusValue::U32(id)])
    }

    pub(super) fn removals(&self) -> impl Iterator<Item = BusMethodCall<'_>> {
        [self.idle, self.input]
            .into_iter()
            .flatten()
            .map(|id| Self::removal(&self.owner, id))
    }

    pub(super) fn observe(
        &mut self,
        signal: &BusSignal,
    ) -> Result<Option<Firing>, GnomeSourceError> {
        if signal.sender.as_deref() == Some(DBUS_SERVICE_NAME)
            && parse_name_owner_changed_signal(signal).is_some_and(|change| {
                change.name == GNOME_IDLE_MONITOR_NAME
                    && change.old_owner.as_deref() == Some(self.owner.as_str())
                    && change.new_owner.as_deref() != Some(self.owner.as_str())
            })
        {
            return Err(GnomeSourceError::Failed(
                "Mutter IdleMonitor owner changed while watching user activity".into(),
            ));
        }
        if signal.sender.as_deref() != Some(&self.owner)
            || signal.path != GNOME_IDLE_MONITOR_PATH
            || signal.interface != GNOME_IDLE_MONITOR_INTERFACE
            || signal.member != "WatchFired"
        {
            return Ok(None);
        }
        let [BusValue::U32(id)] = signal.body.as_slice() else {
            return Ok(None);
        };
        if Some(*id) == self.input {
            self.input = None;
            Ok(Some(Firing::Input))
        } else if Some(*id) == self.idle {
            Ok(Some(Firing::Idle(self.interval)))
        } else {
            Ok(None)
        }
    }
}

fn watch_error(err: SessionBusError) -> GnomeSourceError {
    GnomeSourceError::Failed(format!("failed to watch Mutter user activity: {err}"))
}

pub(super) struct Activity {
    pub(super) watches: Watches,
    pub(super) registration: Option<PendingCall>,
    // Idle can fire while Mutter still owes us the initial input ID.
    initial: Option<ActivityState>,
    pub(super) want_input: bool,
    pub(super) measurement: Option<Measurement>,
}

pub(super) struct Measurement {
    pub(super) request: PullRequest,
    pub(super) phase: Phase,
}

pub(super) enum Phase {
    Arming,
    Reading(PendingCall),
    Received {
        at: Instant,
        last: Option<Instant>,
        retry_at: Instant,
    },
}

impl Measurement {
    pub(super) fn received(at: Instant, reply: Result<BusReply, SessionBusError>) -> Phase {
        let last = reply
            .and_then(|r| r.single_u64())
            .ok()
            .and_then(|ms| at.checked_sub(Duration::from_millis(ms)));
        Phase::Received {
            at,
            last,
            retry_at: at,
        }
    }
}

impl Activity {
    pub(super) fn new(watches: Watches) -> Self {
        Self {
            watches,
            registration: None,
            initial: Some(ActivityState::Unknown),
            want_input: false,
            measurement: None,
        }
    }

    // While draining a disconnected bus, invalidate the old owner's IDs
    // and pending reply without completing a pull before the shared loss.
    pub(super) fn invalidate_watches(&mut self) {
        self.registration = None;
        self.watches.idle = None;
        self.watches.input = None;
    }

    pub(super) fn take_ready(&mut self) -> Option<ActivityState> {
        self.watches.input?;
        self.initial.take()
    }

    pub(super) fn observe(
        &mut self,
        signal: &BusSignal,
        at: Instant,
        handle: &ActivityHandle,
    ) -> Result<Option<Observation>, GnomeSourceError> {
        match self.watches.observe(signal)? {
            Some(Firing::Input) => {
                handle.received_input(at);
                Ok(Some(Observation::Input))
            }
            Some(Firing::Idle(interval)) => {
                let reading = ActivityState::LastActiveAt(at - interval);
                if let Some(initial) = &mut self.initial {
                    *initial = reading;
                    return Ok(None);
                }
                self.want_input = true;
                Ok(Some(Observation::Watch(Ok(reading))))
            }
            None => Ok(None),
        }
    }

    fn arm(&mut self, bus: &mut dyn SessionBusClient) -> Result<(), GnomeSourceError> {
        while self.registration.is_none() {
            let Some(call) = self.watches.registration() else {
                break;
            };
            match bus.start_call(call).map_err(watch_error)? {
                BusCall::Ready(reply) => self.watches.accept(Ok(reply))?,
                BusCall::Pending(call) => self.registration = Some(call),
            }
        }
        Ok(())
    }

    pub(super) fn finish_query(&mut self, outcome: PullOutcome) {
        if let Some(m) = self.measurement.take() {
            m.request.complete(outcome);
        }
    }

    pub(super) fn pending_read(&self) -> Option<PendingCall> {
        match self.measurement.as_ref()?.phase {
            Phase::Reading(call) => Some(call),
            _ => None,
        }
    }

    pub(super) fn measurement_due(&self) -> Option<Instant> {
        match self.measurement.as_ref()?.phase {
            Phase::Received { retry_at, .. } => Some(retry_at),
            _ => None,
        }
    }

    pub(super) fn service_requests(
        &mut self,
        bus: &mut dyn SessionBusClient,
        handle: &ActivityHandle,
        needs_pull: bool,
        now: &impl Fn() -> Instant,
    ) -> Result<(), GnomeSourceError> {
        if let Some(request) = handle.take_query() {
            self.finish_query(PullOutcome::Cancelled);
            self.measurement = Some(Measurement {
                request,
                phase: Phase::Arming,
            });
        }
        if !needs_pull
            || self
                .measurement
                .as_ref()
                .is_some_and(|m| m.request.is_cancelled())
        {
            self.finish_query(PullOutcome::Unchanged);
        }
        let measuring = matches!(
            self.measurement.as_ref().map(|m| &m.phase),
            Some(Phase::Arming)
        );
        if self.initial.is_some()
            || self.want_input
            || measuring
            || handle.input_from().is_some_and(|at| at <= now())
        {
            self.arm(bus)?;
            self.want_input = false;
        }
        if measuring && self.registration.is_none() {
            let reply = bus.start_call(self.watches.idle_time());
            self.measurement.as_mut().unwrap().phase = match reply {
                Ok(BusCall::Pending(call)) => Phase::Reading(call),
                Ok(BusCall::Ready(reply)) => Measurement::received(now(), Ok(reply)),
                Err(err) => Measurement::received(now(), Err(err)),
            };
        }
        Ok(())
    }
}
