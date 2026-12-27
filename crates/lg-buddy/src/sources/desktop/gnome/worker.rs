//! One connection and one signal dispatcher for all selected GNOME capabilities.
use super::inhibition::{self, SessionManager, RECONCILE_INTERVAL};
use super::mutter::{Activity, ActivityHandle, Measurement, Phase, Watches};
use super::state::{GnomeState, ManagerReading, Observation};
use super::{
    gnome_service_status_from_session_bus, resolve_screen_saver_owner, GnomeSourceError,
    TrustedScreenSaverSignals, ACTIVITY_SIGNALS, GNOME_BUS_PROCESS_INTERVAL,
    GNOME_IDLE_MONITOR_NAME, GNOME_REQUIRED_SERVICES_REASON, GNOME_SCREEN_SAVER_NAME,
    GNOME_SHELL_NAME, OWNER_CHANGES,
};
use crate::inhibition::{InhibitionStatus, PushInhibition};
use crate::session::activity::{ActivityObservation, PullActivity, PushActivity, WakeEvent};
use crate::session::SessionEvent;
use crate::session_bus::{
    new_session_bus_client, parse_name_owner_changed_signal, BusEvent, BusSignal, BusSignalMatch,
    PendingCall, SessionBusClient, SessionBusError, DBUS_SERVICE_NAME,
};
use crate::sources::desktop::{
    wait_for_retry, AdapterUpdate, PullOutcome, SourceAdapter, SourceId, UpdateSender, UpdateSink,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::TrySendError,
    Arc,
};
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Availability(AtomicBool);

impl PushInhibition for Availability {
    fn is_available(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) struct GnomeSource {
    activity: Option<Arc<ActivityHandle>>,
    inhibition: Option<Arc<Availability>>,
}

impl SourceAdapter for GnomeSource {
    fn id(&self) -> SourceId {
        SourceId::Gnome
    }
    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        Some(self.activity.clone()?)
    }
    fn pull_activity(&self) -> Option<Arc<dyn PullActivity>> {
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
            Some(updates.as_ref()),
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
        pull_sink: Option<&dyn UpdateSink>,
        mut publish: impl FnMut(AdapterUpdate),
    ) {
        let mut state = GnomeState::default();
        let mut send = |update: AdapterUpdate| {
            if let (Some(handle), Some(reading)) = (&self.activity, &update.activity) {
                handle.set_available(matches!(reading, ActivityObservation::Available { .. }));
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
            let lost = matches!(update.activity, Some(ActivityObservation::Unavailable(_)));
            publish(update);
            if lost {
                if let Some(handle) = &self.activity {
                    handle.fail_queued_query();
                }
            }
        };
        while !stop.load(Ordering::Acquire) {
            let mut connection = Connection::new(self, now(), &mut state);
            let result = connect()
                .and_then(|mut bus| connection.watch(&mut bus, stop, &now, pull_sink, &mut send));
            if stop.load(Ordering::Acquire) {
                connection.retire_activity();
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
                send(connection.state.observe(now(), loss));
                connection.retire_activity();
                retry(stop);
            }
        }
        if let Some(handle) = &self.activity {
            handle.set_available(false);
            handle.fail_queued_query();
        }
        if let Some(handle) = &self.inhibition {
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

struct Connection<'a> {
    state: &'a mut GnomeState,
    handle: Option<&'a ActivityHandle>,
    activity: Capability<Activity>,
    retired_registrations: Vec<(PendingCall, String)>,
    screen_saver: Option<TrustedScreenSaverSignals>,
    manager: Capability<SessionManager>,
}

impl<'a> Connection<'a> {
    fn new(source: &'a GnomeSource, now: Instant, state: &'a mut GnomeState) -> Self {
        Self {
            state,
            handle: source.activity.as_deref(),
            activity: Capability::new(ACTIVITY_SIGNALS, source.activity.as_ref().map(|_| now)),
            retired_registrations: Vec::new(),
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
        Watches::resolve(bus, self.handle.unwrap().interval()).map(Activity::new)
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
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        self.manager.service = None;
        self.manager.due = Some(at + RETRY);
        publish(self.state.observe(at, Observation::SessionManager(status)));
    }

    fn activity_failed(
        &mut self,
        bus: &mut dyn SessionBusClient,
        err: GnomeSourceError,
        at: Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        // Neither a local timeout nor a name change cancels a registration
        // on the original connection. Keep its serial solely for cleanup.
        if let Some(activity) = &self.activity.service {
            if let Some(call) = activity.registration {
                self.retired_registrations
                    .push((call, activity.watches.owner.clone()));
            }
            for remove in activity.watches.removals() {
                let _ = bus.start_call(remove);
            }
        }
        self.activity.due = Some(at + RETRY);
        publish(self.state.observe(at, Observation::Watch(Err(reason(err)))));
        self.retire_activity();
    }

    // The runner drains publications before handling a pull completion. Keep
    // the reply channel live through the corresponding loss publication.
    fn retire_activity(&mut self) {
        if let Some(mut activity) = self.activity.service.take() {
            activity.finish_query(PullOutcome::Failed);
        }
    }

    fn start_due(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        let at = now();
        if self.activity.due.is_some_and(|due| at >= due) {
            let result = self.start_activity(bus);
            if !bus.is_connected() {
                return;
            }
            match result {
                Err(err) => self.activity_failed(bus, err, now(), publish),
                Ok(activity) => {
                    self.activity.service = Some(activity);
                    self.activity.due = None;
                }
            }
        }
        if let (Some(activity), Some(handle)) = (&mut self.activity.service, self.handle) {
            let result = activity.service_requests(bus, handle, self.state.needs_pull(), now);
            if !bus.is_connected() {
                return;
            }
            if let Err(err) = result {
                self.activity_failed(bus, err, now(), publish);
            } else if let Some(reading) = activity.take_ready() {
                publish(self.state.observe(now(), Observation::Watch(Ok(reading))));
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

    // GetNameOwner gives the owner at lookup time. If the bus already queued
    // transfers, the first one's old owner identifies the sender to trust at
    // the front of the queue. Preserve intervening replies and signals for
    // normal dispatch, including their observation times. Never wait for traffic.
    fn queued_at_lookup(
        bus: &mut impl SessionBusClient,
        pending: &mut [Option<PendingCall>],
        now: &impl Fn() -> Instant,
        screen_saver: &mut TrustedScreenSaverSignals,
    ) -> Result<Vec<(Instant, Option<BusEvent>)>, SessionBusError> {
        let mut queued = Vec::new();
        loop {
            let event = bus.next_event(Duration::ZERO, pending)?;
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

    fn watch(
        &mut self,
        bus: &mut impl SessionBusClient,
        stop: &AtomicBool,
        now: &impl Fn() -> Instant,
        pull_sink: Option<&dyn UpdateSink>,
        publish: &mut impl FnMut(AdapterUpdate),
    ) -> Result<(), SessionBusError> {
        bus.add_signal_match(OWNER_CHANGES)?;
        let mut queued = std::vec::IntoIter::default();
        let mut pending = Vec::with_capacity(3);
        while !stop.load(Ordering::Acquire) {
            let awaiting_owner = self.screen_saver.is_none();
            if bus.is_connected() {
                self.start_due(bus, now, publish);
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            // A disconnecting read can leave a watch reply and its firing in
            // libdbus. Keep dispatching them in order without starting new work.
            let connected = bus.is_connected();
            let activity = self.activity.service.as_ref();
            let watch = activity.and_then(|a| a.registration);
            let sample = activity.and_then(Activity::pending_read);
            let manager = self.manager.service.as_ref().filter(|_| connected);
            let read = manager.and_then(SessionManager::pending_call);
            pending.clear();
            pending.extend([watch, read, sample]);
            pending.extend(
                self.retired_registrations
                    .iter()
                    .map(|(call, _)| Some(*call)),
            );
            if let (true, Some(screen_saver)) = (awaiting_owner, &mut self.screen_saver) {
                queued = Self::queued_at_lookup(bus, &mut pending, now, screen_saver)?.into_iter();
            }
            // After owner validation, consume the existing queue without
            // waiting for new traffic from any of the services.
            let timeout = if !connected || manager.is_some_and(SessionManager::draining) {
                Duration::ZERO
            } else {
                let at = now();
                let mut wait = GNOME_BUS_PROCESS_INTERVAL;
                if let Some(delay) = self
                    .handle
                    .and_then(ActivityHandle::input_from)
                    .and_then(|from| from.checked_duration_since(at))
                    .filter(|d| !d.is_zero())
                {
                    wait = wait.min(delay);
                }
                // Fresh traffic must not restart the wait for queue space.
                // At the deadline, drain queued invalidations before retrying.
                if !manager.is_some_and(SessionManager::reconciling_change) {
                    if let Some(due) = activity.and_then(Activity::measurement_due) {
                        wait = wait.min(due.saturating_duration_since(at));
                    }
                }
                wait
            };
            let (at, event) = match queued.next() {
                Some(queued) => queued,
                None => match bus.next_event(timeout, &pending) {
                    Err(_) if connected && !bus.is_connected() => continue,
                    result => (now(), result?),
                },
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            match event {
                Some(BusEvent::Signal(signal)) => self.dispatch(bus, &signal, at, publish),
                Some(BusEvent::Reply(call, result)) if Some(call) == watch => {
                    let activity = self.activity.service.as_mut().expect("pending watch");
                    activity.registration = matches!(result, Err(SessionBusError::ReplyTimeout(_)))
                        .then(|| call.for_cleanup());
                    if let Err(err) = activity.watches.accept(result) {
                        if bus.is_connected() {
                            self.activity_failed(bus, err, at, publish);
                        }
                    } else if let Some(reading) = activity.take_ready() {
                        if bus.is_connected() {
                            publish(self.state.observe(at, Observation::Watch(Ok(reading))));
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
                                publish,
                            );
                        }
                    }
                }
                Some(BusEvent::Reply(call, result)) if Some(call) == sample => {
                    let measurement = self
                        .activity
                        .service
                        .as_mut()
                        .and_then(|a| a.measurement.as_mut())
                        .expect("pending idle measurement");
                    measurement.phase = Measurement::received(at, result);
                }
                Some(BusEvent::Reply(call, result)) => {
                    if let Some(index) = self
                        .retired_registrations
                        .iter()
                        .position(|(old, _)| *old == call)
                    {
                        if matches!(result, Err(SessionBusError::ReplyTimeout(_))) {
                            self.retired_registrations[index].0 = call.for_cleanup();
                            continue;
                        }
                        let (_, owner) = self.retired_registrations.swap_remove(index);
                        if let Ok(id) = Watches::registration_id(result) {
                            let _ = bus.start_call(Watches::removal(&owner, id));
                        }
                    }
                }
                None => {
                    // Drain queued invalidations before accepting the snapshot.
                    let dirty = self.manager.due.is_some();
                    if let Some(snapshot) = self
                        .manager
                        .service
                        .as_mut()
                        .and_then(|manager| manager.take_snapshot(dirty))
                    {
                        self.manager.due = Some(at + RECONCILE_INTERVAL);
                        let release = self.state.needs_pull() && !snapshot.inhibited;
                        publish(self.state.observe(
                            snapshot.observed_at,
                            Observation::SessionManager(ManagerReading::IsInhibited(
                                snapshot.inhibited,
                            )),
                        ));
                        if release {
                            if let Some(activity) = &mut self.activity.service {
                                activity.want_input = true;
                                activity.finish_query(PullOutcome::Unchanged);
                            }
                        }
                    }
                    // A change signal can precede either method reply. Finish
                    // the observed refresh and drain queued signals first.
                    if !self
                        .manager
                        .service
                        .as_ref()
                        .is_some_and(SessionManager::reconciling_change)
                    {
                        self.commit_measurement(at, pull_sink);
                    }
                }
            }
        }
        Ok(())
    }

    fn commit_measurement(&mut self, now: Instant, sink: Option<&dyn UpdateSink>) {
        let Some(activity) = self.activity.service.as_mut() else {
            return;
        };
        let Some(Measurement {
            request,
            phase: Phase::Received { at, last, retry_at },
        }) = activity.measurement.as_mut()
        else {
            return;
        };
        if request.is_cancelled() {
            activity.finish_query(PullOutcome::Cancelled);
            return;
        }
        // Only commit the reading and failure count if the ordinary queue
        // accepts this pull. Push events can still supersede it while full.
        let mut next = self.state.clone();
        if let Some(update) = next.measurement(*at, *last) {
            let sink = sink.expect("activity measurement sink");
            match sink.try_send_pull(request, update) {
                Ok(true) => {}
                Ok(false) => return activity.finish_query(PullOutcome::Cancelled),
                Err(TrySendError::Disconnected(_)) => {
                    return activity.finish_query(PullOutcome::Failed)
                }
                Err(TrySendError::Full(_)) => {
                    *retry_at = now + GNOME_BUS_PROCESS_INTERVAL;
                    return;
                }
            }
        }
        *self.state = next;
        let outcome = if last.is_some() {
            PullOutcome::Updated
        } else {
            PullOutcome::Failed
        };
        activity.finish_query(outcome);
    }

    fn dispatch(
        &mut self,
        bus: &mut dyn SessionBusClient,
        signal: &BusSignal,
        at: Instant,
        publish: &mut impl FnMut(AdapterUpdate),
    ) {
        if let Some(screen_saver) = &mut self.screen_saver {
            match screen_saver.observe(signal) {
                Some(SessionEvent::Active) => publish(
                    self.state
                        .observe(at, Observation::Wake(WakeEvent::ProviderActive)),
                ),
                Some(SessionEvent::WakeRequested) => publish(
                    self.state
                        .observe(at, Observation::Wake(WakeEvent::WakeRequested)),
                ),
                _ => {}
            }
        }
        if let (Some(activity), Some(handle)) = (&mut self.activity.service, self.handle) {
            match activity.observe(signal, at, handle) {
                Ok(Some(observation)) => {
                    publish(self.state.observe(at, observation));
                    activity.finish_query(PullOutcome::Unchanged);
                }
                Err(err) if bus.is_connected() => self.activity_failed(bus, err, at, publish),
                Err(_) => activity.invalidate_watches(),
                Ok(None) => {}
            }
        }
        if !bus.is_connected() {
            return;
        }
        if let Some(manager) = &mut self.manager.service {
            match manager.needs_refresh(signal) {
                Ok(true) => self.manager.due = Some(at),
                Ok(false) => {}
                Err(err) => {
                    self.manager_failed(ManagerReading::Unavailable(reason(err)), at, publish);
                }
            }
        }

        // A replacement is both a loss and an acquisition. Publish the loss
        // before taking a fresh snapshot from the new unique owner.
        if signal.sender.as_deref() != Some(DBUS_SERVICE_NAME) {
            return;
        }
        let Some(change) = parse_name_owner_changed_signal(signal) else {
            return;
        };
        if change.new_owner.is_none() {
            // Only loss of the unique name ends the peer's connection.
            self.retired_registrations
                .retain(|(_, owner)| *owner != change.name);
            return;
        }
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
