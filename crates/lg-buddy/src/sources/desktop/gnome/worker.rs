//! One connection and one signal dispatcher for all selected GNOME capabilities.
use super::inhibition::{self, SessionManager, RECONCILE_INTERVAL};
use super::state::{GnomeState, ManagerReading, Observation};
use super::{
    gnome_service_status_from_session_bus, resolve_screen_saver_owner, Activity, GnomeSourceError,
    TrustedScreenSaverSignals, ACTIVITY_SIGNALS, GNOME_BUS_PROCESS_INTERVAL,
    GNOME_IDLE_MONITOR_NAME, GNOME_REQUIRED_SERVICES_REASON, GNOME_SCREEN_SAVER_NAME,
    GNOME_SHELL_NAME, OWNER_CHANGES,
};
use crate::inhibition::{InhibitionStatus, PushInhibition};
use crate::session::activity::{ActivityObservation, PushActivity, WakeEvent};
use crate::session::SessionEvent;
use crate::session_bus::{
    new_session_bus_client, parse_name_owner_changed_signal, BusEvent, BusSignal, BusSignalMatch,
    PendingCall, SessionBusClient, SessionBusError, DBUS_SERVICE_NAME,
};
use crate::sources::desktop::{
    wait_for_retry, AdapterUpdate, SourceAdapter, SourceId, UpdateSender,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Availability(AtomicBool);

impl PushActivity for Availability {
    fn is_available(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
impl PushInhibition for Availability {
    fn is_available(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) struct GnomeSource {
    activity: Option<Arc<Availability>>,
    inhibition: Option<Arc<Availability>>,
}

impl SourceAdapter for GnomeSource {
    fn id(&self) -> SourceId {
        SourceId::Gnome
    }
    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        Some(self.activity.clone()?)
    }
    fn push_inhibition(&self) -> Option<Arc<dyn PushInhibition>> {
        Some(self.inhibition.clone()?)
    }
    fn run(self: Box<Self>, updates: UpdateSender, stop: &AtomicBool) {
        self.run_with(
            stop,
            new_session_bus_client,
            wait_for_retry,
            Instant::now,
            |update| {
                let _ = updates.send(update);
            },
        );
    }
}

impl GnomeSource {
    pub(crate) fn new(activity: bool, inhibition: bool) -> Self {
        Self {
            activity: activity.then(Arc::default),
            inhibition: inhibition.then(Arc::default),
        }
    }

    pub(super) fn run_with<B: SessionBusClient>(
        &self,
        stop: &AtomicBool,
        mut connect: impl FnMut() -> Result<B, SessionBusError>,
        mut retry: impl FnMut(&AtomicBool),
        now: impl Fn() -> Instant,
        mut publish: impl FnMut(AdapterUpdate),
    ) {
        let mut state = GnomeState::default();
        let mut observe = |at, observation| {
            let update = state.observe(at, observation);
            if let (Some(handle), Some(reading)) = (&self.activity, &update.activity) {
                handle.0.store(
                    matches!(reading, ActivityObservation::Available { .. }),
                    Ordering::Release,
                );
            }
            if let (Some(handle), Some(reading)) = (&self.inhibition, &update.inhibition) {
                handle.0.store(
                    matches!(
                        reading,
                        InhibitionStatus::Clear | InhibitionStatus::Inhibited
                    ),
                    Ordering::Release,
                );
            }
            publish(update);
        };
        while !stop.load(Ordering::Acquire) {
            let result = connect().and_then(|mut bus| {
                let mut connection = Connection::new(self, now());
                connection.watch(&mut bus, stop, &now, &mut observe)
            });
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Err(error) = result {
                let reason = reason(error);
                let loss = match (&self.activity, &self.inhibition) {
                    (Some(_), Some(_)) => Observation::Disconnected(reason),
                    (Some(_), None) => Observation::Watch(Err(reason)),
                    (None, Some(_)) => {
                        Observation::SessionManager(ManagerReading::Unavailable(reason))
                    }
                    (None, None) => break,
                };
                observe(now(), loss);
                retry(stop);
            }
        }
        for handle in self.activity.iter().chain(&self.inhibition) {
            handle.0.store(false, Ordering::Release);
        }
    }
}

fn reason(error: impl std::fmt::Display) -> String {
    error.to_string().chars().take(512).collect()
}

// Keep successful AddMatch calls on this connection when a later match or
// service lookup fails. A retry only installs the outstanding rules.
struct Capability<T> {
    rules: std::array::IntoIter<BusSignalMatch<'static>, 2>,
    service: Option<T>,
    due: Option<Instant>,
}

impl<T> Capability<T> {
    fn new(rules: [BusSignalMatch<'static>; 2], due: Option<Instant>) -> Self {
        Self {
            rules: rules.into_iter(),
            service: None,
            due,
        }
    }

    fn subscribe(&mut self, bus: &mut impl SessionBusClient) -> Result<(), SessionBusError> {
        while let Some(rule) = self.rules.as_slice().first() {
            bus.add_signal_match(*rule)?;
            self.rules.next();
        }
        Ok(())
    }
}

struct Connection {
    activity: Capability<Activity>,
    screen_saver: Option<TrustedScreenSaverSignals>,
    manager: Capability<SessionManager>,
}

impl Connection {
    fn new(source: &GnomeSource, now: Instant) -> Self {
        Self {
            activity: Capability::new(ACTIVITY_SIGNALS, source.activity.as_ref().map(|_| now)),
            screen_saver: None,
            manager: Capability::new(
                inhibition::subscriptions(),
                source.inhibition.as_ref().map(|_| now),
            ),
        }
    }

    fn start_activity(
        &mut self,
        bus: &mut impl SessionBusClient,
    ) -> Result<Activity, GnomeSourceError> {
        self.activity
            .subscribe(bus)
            .map_err(|error| GnomeSourceError::Failed(reason(error)))?;
        if !gnome_service_status_from_session_bus(bus).can_start() {
            return Err(GnomeSourceError::Unavailable(
                GNOME_REQUIRED_SERVICES_REASON,
            ));
        }
        // Seed trust once per connection. A later lookup during a Mutter retry
        // could see a reacquisition ahead of signals still in the queue.
        if self.screen_saver.is_none() {
            let owner = resolve_screen_saver_owner(bus).map_err(|err| {
                GnomeSourceError::Failed(format!(
                    "failed to resolve GNOME ScreenSaver owner: {err}"
                ))
            })?;
            self.screen_saver = Some(TrustedScreenSaverSignals::new(Some(owner)));
        }
        Activity::connect(bus)
    }

    fn refresh(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Result<(), ManagerReading> {
        let unavailable = |err| ManagerReading::Unavailable(reason(err));
        self.manager.subscribe(bus).map_err(unavailable)?;
        if self.manager.service.is_none() {
            self.manager.service = SessionManager::connect(bus).map_err(unavailable)?;
        }
        self.manager
            .service
            .as_mut()
            .ok_or(ManagerReading::Absent)?
            .read(bus, now)
            .map_err(unavailable)
    }

    fn manager_failed(
        &mut self,
        status: ManagerReading,
        at: Instant,
        observe: &mut impl FnMut(Instant, Observation),
    ) {
        self.manager.service = None;
        self.manager.due = Some(at + RETRY);
        observe(at, Observation::SessionManager(status));
    }

    fn activity_failed(
        &mut self,
        err: GnomeSourceError,
        at: Instant,
        observe: &mut impl FnMut(Instant, Observation),
    ) {
        self.activity.service = None;
        self.activity.due = Some(at + RETRY);
        observe(at, Observation::Watch(Err(reason(err))));
    }

    fn start_due(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
        observe: &mut impl FnMut(Instant, Observation),
    ) {
        let at = now();
        if self.activity.due.is_some_and(|due| at >= due) {
            let result = self.start_activity(bus);
            if !bus.is_connected() {
                return;
            }
            match result {
                Err(err) => self.activity_failed(err, now(), observe),
                Ok(activity) => {
                    let registering = activity.registering();
                    self.activity.service = Some(activity);
                    self.activity.due = None;
                    if !registering {
                        observe(now(), Observation::Watch(Ok(())));
                    }
                }
            }
        }
        // Drain queued invalidations before starting the next read.
        if self.manager.due.is_some_and(|due| at >= due)
            && self
                .manager
                .service
                .as_ref()
                .is_none_or(SessionManager::idle)
        {
            self.manager.due = None;
            if let Err(status) = self.refresh(bus, now) {
                if bus.is_connected() {
                    self.manager_failed(status, now(), observe);
                }
            }
        }
    }

    // GetNameOwner gives the owner at lookup time. If the bus already queued
    // transfers, the first one's old owner identifies the sender to trust at
    // the front of the queue. Preserve intervening replies and signals for
    // normal dispatch, including their observation times. Never wait for traffic.
    fn queued_at_lookup(
        bus: &mut impl SessionBusClient,
        mut pending: [Option<PendingCall>; 2],
        now: &impl Fn() -> Instant,
        screen_saver: &mut TrustedScreenSaverSignals,
    ) -> Result<Vec<(Instant, Option<BusEvent>)>, SessionBusError> {
        let mut queued = Vec::new();
        loop {
            let event = bus.next_event(Duration::ZERO, &pending)?;
            let at = now();
            let done = match &event {
                Some(BusEvent::Signal(signal)) => {
                    if let Some(change) = TrustedScreenSaverSignals::owner_change(signal) {
                        screen_saver.owner = change.old_owner;
                        true
                    } else {
                        false
                    }
                }
                Some(BusEvent::Reply(call, _)) => {
                    // A reply (including a timeout) completes the request now,
                    // even though the dispatcher will apply it during replay.
                    for slot in &mut pending {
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

    fn watch(
        &mut self,
        bus: &mut impl SessionBusClient,
        stop: &AtomicBool,
        now: &impl Fn() -> Instant,
        observe: &mut impl FnMut(Instant, Observation),
    ) -> Result<(), SessionBusError> {
        bus.add_signal_match(OWNER_CHANGES)?;
        let mut queued = std::vec::IntoIter::default();
        while !stop.load(Ordering::Acquire) {
            let awaiting_owner = self.screen_saver.is_none();
            if bus.is_connected() {
                self.start_due(bus, now, observe);
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            // A disconnecting read can leave a watch reply and its firing in
            // libdbus. Keep dispatching them in order without starting new work.
            let connected = bus.is_connected();
            let watch = self
                .activity
                .service
                .as_ref()
                .and_then(Activity::pending_call);
            let manager = self.manager.service.as_ref().filter(|_| connected);
            let read = manager.and_then(SessionManager::pending_call);
            if let (true, Some(screen_saver)) = (awaiting_owner, &mut self.screen_saver) {
                queued = Self::queued_at_lookup(bus, [watch, read], now, screen_saver)?.into_iter();
            }
            // After owner validation, consume the existing queue without
            // waiting for new traffic from any of the services.
            let timeout = if !connected || manager.is_some_and(SessionManager::draining) {
                Duration::ZERO
            } else {
                GNOME_BUS_PROCESS_INTERVAL
            };
            let (at, event) = match queued.next() {
                Some(queued) => queued,
                None => match bus.next_event(timeout, &[watch, read]) {
                    Err(_) if connected && !bus.is_connected() => continue,
                    result => (now(), result?),
                },
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            match event {
                Some(BusEvent::Signal(signal)) => self.dispatch(bus, &signal, at, observe),
                Some(BusEvent::Reply(call, result)) if Some(call) == watch => {
                    let activity = self.activity.service.as_mut().expect("pending watch");
                    let registering = activity.registering();
                    let result = activity.accept(result);
                    if bus.is_connected() {
                        match result {
                            Err(err) => self.activity_failed(err, at, observe),
                            Ok(()) if registering => observe(at, Observation::Watch(Ok(()))),
                            Ok(()) => {}
                        }
                    }
                }
                None if !connected => {
                    return Err(SessionBusError::Transport(
                        "GNOME session bus disconnected".into(),
                    ))
                }
                // This read can itself discover the disconnect. Do not start
                // owner validation or commit a snapshot on a lost connection.
                _ if !bus.is_connected() => continue,
                Some(BusEvent::Reply(call, result)) if Some(call) == read => {
                    let manager = self.manager.service.as_mut().expect("pending read");
                    if let Err(err) = result.and_then(|reply| manager.reply(bus, reply, at)) {
                        if bus.is_connected() {
                            self.manager_failed(
                                ManagerReading::Unavailable(reason(err)),
                                at,
                                observe,
                            );
                        }
                    }
                }
                Some(BusEvent::Reply(..)) => continue,
                None => {
                    // Drain queued invalidations before accepting the snapshot.
                    if let Some(snapshot) = self
                        .manager
                        .service
                        .as_mut()
                        .and_then(SessionManager::take_snapshot)
                    {
                        if self.manager.due.is_none() {
                            self.manager.due = Some(at + RECONCILE_INTERVAL);
                            observe(
                                snapshot.observed_at,
                                Observation::SessionManager(ManagerReading::IsInhibited(
                                    snapshot.inhibited,
                                )),
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn dispatch(
        &mut self,
        bus: &mut dyn SessionBusClient,
        signal: &BusSignal,
        at: Instant,
        observe: &mut impl FnMut(Instant, Observation),
    ) {
        if let Some(screen_saver) = &mut self.screen_saver {
            match screen_saver.observe(signal) {
                Some(SessionEvent::Active) => {
                    observe(at, Observation::Wake(WakeEvent::ProviderActive))
                }
                Some(SessionEvent::WakeRequested) => {
                    observe(at, Observation::Wake(WakeEvent::WakeRequested))
                }
                _ => {}
            }
        }
        if let Some(activity) = &mut self.activity.service {
            let result = activity.observe(bus, signal, |wake| {
                observe(at, Observation::Wake(wake));
            });
            if let Some(err) = result.err().filter(|_| bus.is_connected()) {
                self.activity_failed(err, at, observe);
            }
        }
        if !bus.is_connected() {
            return;
        }
        if let Some(manager) = &self.manager.service {
            match manager.needs_refresh(signal) {
                Ok(true) => self.manager.due = Some(at),
                Ok(false) => {}
                Err(err) => {
                    self.manager_failed(ManagerReading::Unavailable(reason(err)), at, observe);
                }
            }
        }

        // A replacement is both a loss and an acquisition. Publish the loss
        // before taking a fresh snapshot from the new unique owner.
        if signal.sender.as_deref() != Some(DBUS_SERVICE_NAME) {
            return;
        }
        let Some(change) =
            parse_name_owner_changed_signal(signal).filter(|c| c.new_owner.is_some())
        else {
            return;
        };
        match change.name.as_str() {
            GNOME_IDLE_MONITOR_NAME | GNOME_SCREEN_SAVER_NAME | GNOME_SHELL_NAME
                if self.activity.due.is_some() =>
            {
                self.activity.due = Some(at)
            }
            inhibition::SERVICE if self.manager.service.is_none() && self.manager.due.is_some() => {
                self.manager.due = Some(at)
            }
            _ => {}
        }
    }
}
