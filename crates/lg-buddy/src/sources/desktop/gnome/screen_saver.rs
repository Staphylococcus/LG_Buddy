//! ScreenSaver ownership and provider wakes on one bus connection.
use super::{
    map_screen_saver_signal, resolve_screen_saver_owner, GnomeSourceError, GNOME_SCREEN_SAVER_NAME,
    OWNER_CHANGES,
};
use crate::session::activity::WakeEvent;
use crate::session::SessionEvent;
use crate::session_bus::{
    parse_name_owner_changed_signal, BusEvent, BusSignal, PendingCall, SessionBusClient,
    SessionBusError,
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TrustedScreenSaverSignals {
    owner: Option<String>,
}

impl TrustedScreenSaverSignals {
    pub(super) fn new(owner: Option<String>) -> Self {
        Self { owner }
    }

    fn owner_change(signal: &BusSignal) -> Option<crate::session_bus::NameOwnerChanged> {
        if !OWNER_CHANGES.matches(signal) {
            return None;
        }
        parse_name_owner_changed_signal(signal)
            .filter(|change| change.name == GNOME_SCREEN_SAVER_NAME)
    }

    pub(super) fn observe(&mut self, signal: &BusSignal) -> Option<SessionEvent> {
        if let Some(change) = Self::owner_change(signal) {
            if change.old_owner == self.owner {
                self.owner = change.new_owner;
            }
            return None;
        }

        if self.owner.is_none() || signal.sender.as_deref() != self.owner.as_deref() {
            return None;
        }

        map_screen_saver_signal(signal)
    }

    pub(super) fn resolve(bus: &mut impl SessionBusClient) -> Result<Self, GnomeSourceError> {
        resolve_screen_saver_owner(bus)
            .map(|owner| Self::new(Some(owner)))
            .map_err(|err| {
                GnomeSourceError::Failed(format!(
                    "failed to resolve GNOME ScreenSaver owner: {err}"
                ))
            })
    }

    pub(super) fn wake(&mut self, signal: &BusSignal) -> Option<WakeEvent> {
        match self.observe(signal) {
            Some(SessionEvent::Active) => Some(WakeEvent::ProviderActive),
            Some(SessionEvent::WakeRequested) => Some(WakeEvent::WakeRequested),
            _ => None,
        }
    }

    // GetNameOwner gives the owner at lookup time. If the bus already queued
    // transfers, the first one's old owner identifies the sender to trust at
    // the front of the queue. Preserve intervening replies and signals for
    // normal dispatch, including their observation times. Never wait for traffic.
    pub(super) fn queued_at_lookup(
        &mut self,
        bus: &mut impl SessionBusClient,
        pending: &mut [Option<PendingCall>],
        now: &impl Fn() -> Instant,
    ) -> Result<Vec<(Instant, Option<BusEvent>)>, SessionBusError> {
        let mut queued = Vec::new();
        loop {
            let event = bus.next_event(Duration::ZERO, pending)?;
            let at = now();
            let done = match &event {
                Some(BusEvent::Signal(signal)) => {
                    if let Some(change) = Self::owner_change(signal) {
                        self.owner = change.old_owner;
                        true
                    } else {
                        false
                    }
                }
                Some(BusEvent::Reply(call, _)) => {
                    // A reply (including a timeout) completes the request now,
                    // even though the dispatcher will apply it during replay.
                    for slot in pending.iter_mut() {
                        if slot.as_ref() == Some(call) {
                            *slot = None;
                        }
                    }
                    false
                }
                None => true,
            };
            queued.push((at, event));
            if done {
                return Ok(queued);
            }
        }
    }
}
