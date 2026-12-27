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
    initial_activity: Option<ActivityObservation>,
}

impl Connection {
    fn new(source: &GnomeSource, now: Instant) -> Self {
        Self {
            initial_activity: None,
            activity: Capability::new(ACTIVITY_SIGNALS, source.activity.as_ref().map(|_| now)),
            manager: Capability::new(
                inhibition::subscriptions(),
                source.inhibition.as_ref().map(|_| now),
            ),
        }
    }

    fn start_activity(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> ActivityObservation {
        let result = self
            .activity
            .subscribe(bus)
            .map_err(reason)
            .and_then(|()| Activity::connect(bus).map_err(reason));
        match result {
            Ok(activity) => {
                self.activity.service = Some(activity);
                self.activity.due = None;
                ActivityObservation::Available {
                    state: ActivityState::Unknown,
                    mode: ObservationMode::Push,
                }
            }
            Err(error) => {
                self.activity.due = Some(now() + RETRY);
                ActivityObservation::Unavailable(error)
            }
        }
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
        self.initial_activity = None;
        let mut loss = AdapterUpdate::new(SourceId::Gnome, at);
        loss.activity = Some(ActivityObservation::Unavailable(reason(err)));
        publish(loss);
    }

    fn report_inhibition(
        &mut self,
        status: InhibitionStatus,
        at: Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        let mut update = AdapterUpdate::new(SourceId::Gnome, at);
        update.activity = self.initial_activity.take();
        update.inhibition = Some(status);
        publish(update);
    }

    fn watch(
        &mut self,
        bus: &mut impl SessionBusClient,
        stop: &AtomicBool,
        now: &impl Fn() -> Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) -> Result<(), SessionBusError> {
        bus.add_signal_match(OWNER_CHANGES)?;
        if self.activity.due.is_some() && self.manager.due.is_some() {
            self.initial_activity = Some(self.start_activity(bus, now));
        }
        while !stop.load(Ordering::Acquire) {
            let at = now();
            // libdbus can report a disconnect in the same read that queued
            // earlier signals. Drain those signals before reporting shared loss.
            if !bus.is_connected() {
                let Some(signal) = bus.process(DRAIN_INTERVAL)? else {
                    return Err(SessionBusError::Transport(
                        "GNOME session bus disconnected".into(),
                    ));
                };
                self.dispatch(bus, &signal, now(), publish);
                continue;
            }
            if self.activity.due.is_some_and(|due| at >= due) {
                let status = self.start_activity(bus, now);
                if !bus.is_connected() {
                    continue;
                }
                let mut update = AdapterUpdate::new(SourceId::Gnome, now());
                update.activity = Some(status);
                self.initial_activity = None;
                publish(update);
            }
            // An inhibitor change before or after the reply schedules a fresh
            // read. Finish draining this snapshot before starting the next one.
            if self.manager.due.is_some_and(|due| at >= due)
                && self
                    .manager
                    .service
                    .as_ref()
                    .is_none_or(SessionManager::idle)
            {
                self.manager.due = None;
                let result = self.refresh(bus, now);
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if !bus.is_connected() {
                    continue;
                }
                if let Err(status) = result {
                    self.manager_failed(status, now(), publish);
                }
            }

            // Neither service waits inside the other one's signal handler.
            // Dropping a service also drops its outstanding request.
            let rearm = self.activity.service.as_ref().and_then(|a| a.rearm);
            let manager = self.manager.service.as_ref();
            let read = manager.and_then(SessionManager::pending_call);
            let timeout = if manager.is_some_and(SessionManager::draining) {
                DRAIN_INTERVAL
            } else {
                GNOME_BUS_PROCESS_INTERVAL
            };
            let event = match bus.next_event(timeout, &[rearm, read]) {
                Err(_) if !bus.is_connected() => continue,
                result => result?,
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            let at = now();
            match event {
                Some(BusEvent::Signal(signal)) => self.dispatch(bus, &signal, at, publish),
                Some(BusEvent::Reply(call, result)) if Some(call) == rearm => {
                    let activity = self.activity.service.as_mut().expect("pending rearm");
                    if let Err(err) = activity.rearmed(result) {
                        self.activity_failed(err, at, publish);
                    }
                }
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
