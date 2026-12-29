//! Mutter IdleMonitor protocol. Registration and cleanup always target the
//! unique owner that issued the watch IDs.
use super::{
    GnomeSourceError, GNOME_IDLE_MONITOR_INTERFACE, GNOME_IDLE_MONITOR_NAME,
    GNOME_IDLE_MONITOR_PATH,
};
use crate::config::DEFAULT_IDLE_TIMEOUT;
use crate::session_bus::{
    get_name_owner, parse_name_owner_changed_signal, BusCall, BusMethodCall, BusReply, BusSignal,
    BusValue, PendingCall, SessionBusClient, SessionBusError, DBUS_SERVICE_NAME,
};
use std::time::{Duration, Instant};

pub(super) const DEFAULT_INTERVAL: Duration = Duration::from_secs(DEFAULT_IDLE_TIMEOUT);

/// The probe and the worker install the same pair, targeting one unique owner.
/// The idle watch persists. Only the input watch can be consumed.
pub(super) struct Watches {
    owner: String,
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

    fn registration_id(reply: Result<BusReply, SessionBusError>) -> Result<u32, GnomeSourceError> {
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

    fn removal(owner: &str, id: u32) -> BusMethodCall<'_> {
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

pub(super) struct Mutter {
    watches: Watches,
    registration: Option<PendingCall>,
}

impl Mutter {
    pub(super) fn connect(
        bus: &mut impl SessionBusClient,
        interval: Duration,
    ) -> Result<Self, GnomeSourceError> {
        Ok(Self {
            watches: Watches::resolve(bus, interval)?,
            registration: None,
        })
    }

    pub(super) fn registration(&self) -> Option<PendingCall> {
        self.registration
    }

    pub(super) fn armed(&self) -> bool {
        self.watches.input.is_some()
    }

    pub(super) fn can_arm(&self) -> bool {
        !self.armed() && self.registration.is_none()
    }

    pub(super) fn observe(
        &mut self,
        signal: &BusSignal,
    ) -> Result<Option<Firing>, GnomeSourceError> {
        self.watches.observe(signal)
    }

    pub(super) fn ensure_watches(
        &mut self,
        bus: &mut dyn SessionBusClient,
    ) -> Result<(), GnomeSourceError> {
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

    pub(super) fn registered(
        &mut self,
        reply: Result<BusReply, SessionBusError>,
    ) -> Result<(), GnomeSourceError> {
        // A timeout ends local waiting only. Keep the serial for removal.
        if !matches!(reply, Err(SessionBusError::ReplyTimeout(_))) {
            self.registration = None;
        }
        self.watches.accept(reply)
    }

    pub(super) fn measure(
        &self,
        bus: &mut dyn SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> IdleRead {
        match bus.start_call(self.watches.idle_time()) {
            Ok(BusCall::Pending(call)) => IdleRead::Pending(call),
            Ok(BusCall::Ready(reply)) => IdleRead::received(now(), Ok(reply)),
            Err(err) => IdleRead::received(now(), Err(err)),
        }
    }
}

pub(super) enum IdleRead {
    Pending(PendingCall),
    Received { at: Instant, last: Option<Instant> },
}

impl IdleRead {
    pub(super) fn received(at: Instant, reply: Result<BusReply, SessionBusError>) -> Self {
        let last = reply
            .and_then(|r| r.single_u64())
            .ok()
            .and_then(|ms| at.checked_sub(Duration::from_millis(ms)));
        Self::Received { at, last }
    }
}

/// A peer can relinquish the service name without closing its connection.
/// Keep matching late IDs for removal, never for input or another timeout.
#[derive(Default)]
pub(super) struct RetiredWatches(Vec<(PendingCall, String)>);

impl RetiredWatches {
    pub(super) fn retire(&mut self, bus: &mut dyn SessionBusClient, monitor: Mutter) {
        for remove in monitor.watches.removals() {
            let _ = bus.start_call(remove);
        }
        if let Some(call) = monitor.registration {
            self.0.push((call.for_cleanup(), monitor.watches.owner));
        }
    }

    pub(super) fn pending(&self) -> impl Iterator<Item = PendingCall> + '_ {
        self.0.iter().map(|(call, _)| *call)
    }

    pub(super) fn owner_gone(&mut self, name: &str) {
        self.0.retain(|(_, owner)| owner != name);
    }

    pub(super) fn reply(
        &mut self,
        bus: &mut dyn SessionBusClient,
        call: PendingCall,
        reply: Result<BusReply, SessionBusError>,
    ) {
        // Initial ScreenSaver lookup can buffer a reply before retirement.
        if matches!(reply, Err(SessionBusError::ReplyTimeout(_))) {
            return;
        }
        if let Some(index) = self
            .0
            .iter()
            .position(|(old, _)| *old == call.for_cleanup())
        {
            let (_, owner) = self.0.swap_remove(index);
            if let Ok(id) = Watches::registration_id(reply) {
                let _ = bus.start_call(Watches::removal(&owner, id));
            }
        }
    }
}
