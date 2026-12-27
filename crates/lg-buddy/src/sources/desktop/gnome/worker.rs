//! One connection and one signal dispatcher for all selected GNOME capabilities.
use super::inhibition::{self, SessionManager, DRAIN_INTERVAL, RECONCILE_INTERVAL};
use super::{
    Activity, ACTIVITY_SIGNALS, GNOME_BUS_PROCESS_INTERVAL, GNOME_IDLE_MONITOR_NAME,
    GNOME_SCREEN_SAVER_NAME, GNOME_SHELL_NAME, OWNER_CHANGES,
};
use crate::inhibition::{InhibitionStatus, PushInhibition};
use crate::session::activity::{ActivityObservation, ActivityState, ObservationMode, PushActivity};
use crate::session_bus::{
    new_session_bus_client, parse_name_owner_changed_signal, BusEvent, BusSignal, BusSignalMatch,
    SessionBusClient, SessionBusError, DBUS_SERVICE_NAME,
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
        let mut emit = |update: AdapterUpdate| {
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
                connection.watch(&mut bus, stop, &now, &mut emit)
            });
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Err(error) = result {
                // Both capabilities lost the same transport. Publish that fact once.
                let mut update = AdapterUpdate::new(SourceId::Gnome, now());
                let reason = reason(error);
                update.activity = self
                    .activity
                    .as_ref()
                    .map(|_| ActivityObservation::Unavailable(reason.clone()));
                update.inhibition = self
                    .inhibition
                    .as_ref()
                    .map(|_| InhibitionStatus::Unavailable(reason));
                emit(update);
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
    manager: Capability<SessionManager>,
    // Only the initial connection snapshot combines both readiness reports.
    initial: Option<AdapterUpdate>,
}

impl Connection {
    fn new(source: &GnomeSource, now: Instant) -> Self {
        Self {
            initial: (source.activity.is_some() && source.inhibition.is_some())
                .then(|| AdapterUpdate::new(SourceId::Gnome, now)),
            activity: Capability::new(ACTIVITY_SIGNALS, source.activity.as_ref().map(|_| now)),
            manager: Capability::new(
                inhibition::subscriptions(),
                source.inhibition.as_ref().map(|_| now),
            ),
        }
    }

    fn activity_ready(&mut self, at: Instant, publish: &mut impl FnMut(AdapterUpdate)) {
        let mut update = AdapterUpdate::new(SourceId::Gnome, at);
        update.activity = Some(ActivityObservation::Available {
            state: ActivityState::Unknown,
            mode: ObservationMode::Push,
        });
        self.report_status(update, publish);
    }

    fn refresh(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Result<(), InhibitionStatus> {
        let unavailable = |err| InhibitionStatus::Unavailable(reason(err));
        self.manager.subscribe(bus).map_err(unavailable)?;
        if self.manager.service.is_none() {
            self.manager.service = SessionManager::connect(bus).map_err(unavailable)?;
        }
        self.manager
            .service
            .as_mut()
            .ok_or(InhibitionStatus::Absent)?
            .read(bus, now)
            .map_err(unavailable)
    }

    fn manager_failed(
        &mut self,
        status: InhibitionStatus,
        at: Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        self.manager.service = None;
        self.manager.due = Some(at + RETRY);
        self.report_inhibition(status, at, publish);
    }

    fn activity_failed(
        &mut self,
        err: super::GnomeSourceError,
        at: Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        self.activity.service = None;
        self.activity.due = Some(at + RETRY);
        let mut loss = AdapterUpdate::new(SourceId::Gnome, at);
        loss.activity = Some(ActivityObservation::Unavailable(reason(err)));
        self.report_status(loss, publish);
    }

    fn report_inhibition(
        &mut self,
        status: InhibitionStatus,
        at: Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        let mut update = AdapterUpdate::new(SourceId::Gnome, at);
        update.inhibition = Some(status);
        self.report_status(update, publish);
    }

    fn report_status(
        &mut self,
        mut update: AdapterUpdate,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        // Either request can complete first. Keep the inhibition timestamp
        // when joining initial statuses, and never overwrite a later change.
        if let Some(first) = self.initial.take() {
            if first.activity.is_none() && first.inhibition.is_none() {
                self.initial = Some(update);
                return;
            }
            if first.activity.is_some() && update.inhibition.is_some() {
                update.activity = first.activity;
            } else if first.inhibition.is_some() && update.activity.is_some() {
                update.inhibition = first.inhibition;
                update.observed_at = first.observed_at;
            } else {
                publish(first);
            }
        }
        publish(update);
    }

    fn start_due(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        let at = now();
        if self.activity.due.is_some_and(|due| at >= due) {
            let result = self
                .activity
                .subscribe(bus)
                .map_err(|error| super::GnomeSourceError::Failed(reason(error)))
                .and_then(|()| Activity::connect(bus));
            if !bus.is_connected() {
                return;
            }
            match result {
                Err(err) => self.activity_failed(err, now(), publish),
                Ok(activity) => {
                    let registering = activity.registering();
                    self.activity.service = Some(activity);
                    self.activity.due = None;
                    if !registering {
                        self.activity_ready(now(), publish);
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
                    self.manager_failed(status, now(), publish);
                }
            }
        }
    }

    fn watch(
        &mut self,
        bus: &mut impl SessionBusClient,
        stop: &AtomicBool,
        now: &impl Fn() -> Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) -> Result<(), SessionBusError> {
        bus.add_signal_match(OWNER_CHANGES)?;
        while !stop.load(Ordering::Acquire) {
            if bus.is_connected() {
                self.start_due(bus, now, publish);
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
            let timeout = if !connected {
                Duration::ZERO
            } else if manager.is_some_and(SessionManager::draining) {
                DRAIN_INTERVAL
            } else {
                GNOME_BUS_PROCESS_INTERVAL
            };
            let event = match bus.next_event(timeout, &[watch, read]) {
                Err(_) if connected && !bus.is_connected() => continue,
                result => result?,
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            let at = now();
            match event {
                Some(BusEvent::Signal(signal)) => self.dispatch(bus, &signal, at, publish),
                Some(BusEvent::Reply(call, result)) if Some(call) == watch => {
                    let activity = self.activity.service.as_mut().expect("pending watch");
                    let registering = activity.registering();
                    let result = activity.accept(result);
                    if bus.is_connected() {
                        match result {
                            Err(err) => self.activity_failed(err, at, publish),
                            Ok(()) if registering => self.activity_ready(at, publish),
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
                                InhibitionStatus::Unavailable(reason(err)),
                                at,
                                publish,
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
                            self.report_inhibition(
                                snapshot.status(),
                                snapshot.observed_at,
                                publish,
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
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        if let Some(activity) = &mut self.activity.service {
            let result = activity.observe(bus, signal, |wake| {
                let mut input = AdapterUpdate::new(SourceId::Gnome, at);
                input.wake = Some(wake);
                publish(input);
            });
            if let Some(err) = result.err().filter(|_| bus.is_connected()) {
                self.activity_failed(err, at, publish);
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
                    self.manager_failed(InhibitionStatus::Unavailable(reason(err)), at, publish);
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
