//! Route events from one bus connection and coordinate GNOME observations.
use super::activity::Activity;
use super::inhibition::Monitor;
use super::source::ActivityHandle;
use super::state::{GnomeState, ManagerReading, Observation};
use super::{reason, GNOME_BUS_PROCESS_INTERVAL, OWNER_CHANGES};
use crate::session_bus::{BusEvent, BusSignal, PendingCall, SessionBusClient, SessionBusError};
use crate::sources::desktop::{AdapterUpdate, PullOutcome, UpdateSink};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) struct Connection<'a> {
    activity: Option<Activity<'a>>,
    manager: Option<Monitor>,
    state: &'a mut GnomeState,
    publish: &'a mut dyn FnMut(AdapterUpdate),
    pull_sink: Option<&'a dyn UpdateSink>,
    pending: Vec<Option<PendingCall>>,
    queued: std::vec::IntoIter<(Instant, Option<BusEvent>)>,
}

impl<'a> Connection<'a> {
    pub(super) fn new(
        handle: Option<&'a ActivityHandle>,
        inhibition: bool,
        now: Instant,
        state: &'a mut GnomeState,
        publish: &'a mut dyn FnMut(AdapterUpdate),
        pull_sink: Option<&'a dyn UpdateSink>,
    ) -> Self {
        Self {
            activity: handle.map(|h| Activity::new(h, now)),
            manager: inhibition.then(|| Monitor::new(now)),
            state,
            publish,
            pull_sink,
            pending: Vec::with_capacity(3),
            queued: std::vec::IntoIter::default(),
        }
    }

    pub(super) fn watch(
        &mut self,
        bus: &mut impl SessionBusClient,
        stop: &AtomicBool,
        now: &impl Fn() -> Instant,
    ) -> Result<(), SessionBusError> {
        bus.add_signal_match(OWNER_CHANGES)?;
        while !stop.load(Ordering::Acquire) {
            if bus.is_connected() {
                self.start_due(bus, now)?;
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            let (at, event) = self.next_event(bus, now)?;
            if !stop.load(Ordering::Acquire) {
                self.dispatch(bus, event, at);
            }
        }
        Ok(())
    }

    fn start_due(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Result<(), SessionBusError> {
        let lookup = self
            .activity
            .as_ref()
            .is_some_and(|a| a.screen_saver.is_none());
        if let Some(activity) = &mut self.activity {
            let update = activity.start_due(bus, self.state.needs_pull(), now);
            if bus.is_connected() {
                self.activity_update(now(), update);
            }
        }
        if let Some(manager) = self.manager.as_mut().filter(|_| bus.is_connected()) {
            let status = manager.start_due(bus, now);
            if bus.is_connected() {
                self.manager_update(now(), status);
            }
        }
        if lookup {
            self.collect_pending(bus.is_connected());
            if let Some(saver) = self.activity.as_mut().and_then(|a| a.screen_saver.as_mut()) {
                self.queued = saver
                    .queued_at_lookup(bus, &mut self.pending, now)?
                    .into_iter();
            }
        }
        Ok(())
    }

    fn collect_pending(&mut self, connected: bool) {
        self.pending.clear();
        if let Some(activity) = &self.activity {
            activity.pending(&mut self.pending, connected);
        }
        if connected {
            self.pending
                .push(self.manager.as_ref().and_then(Monitor::pending));
        }
    }

    fn next_event(
        &mut self,
        bus: &mut impl SessionBusClient,
        now: &impl Fn() -> Instant,
    ) -> Result<(Instant, Option<BusEvent>), SessionBusError> {
        if let Some(queued) = self.queued.next() {
            return Ok(queued);
        }
        loop {
            let connected = bus.is_connected();
            self.collect_pending(connected);
            let wait = if connected {
                self.wait(now())
            } else {
                Duration::ZERO
            };
            match bus.next_event(wait, &self.pending) {
                // A failed read can leave earlier replies and signals in libdbus.
                Err(_) if connected && !bus.is_connected() => continue,
                Ok(None) if !connected => {
                    return Err(SessionBusError::Transport(
                        "GNOME session bus disconnected".into(),
                    ))
                }
                result => return Ok((now(), result?)),
            }
        }
    }

    fn reconciling(&self) -> bool {
        self.manager
            .as_ref()
            .is_some_and(Monitor::reconciling_change)
    }

    fn wait(&self, at: Instant) -> Duration {
        if self.manager.as_ref().is_some_and(Monitor::draining) {
            return Duration::ZERO;
        }
        let Some(activity) = &self.activity else {
            return GNOME_BUS_PROCESS_INTERVAL;
        };
        let mut wait = GNOME_BUS_PROCESS_INTERVAL;
        if let Some(due) = activity.input_deadline() {
            wait = wait.min(due.saturating_duration_since(at));
        }
        if !self.reconciling() {
            if let Some(due) = activity.publication_due() {
                wait = wait.min(due.saturating_duration_since(at));
            }
        }
        wait
    }

    fn dispatch(&mut self, bus: &mut impl SessionBusClient, event: Option<BusEvent>, at: Instant) {
        match event {
            Some(BusEvent::Signal(signal)) => self.signal(bus, &signal, at),
            Some(BusEvent::Reply(call, result)) => {
                if let Some(manager) = self.manager.as_mut().filter(|m| m.pending() == Some(call)) {
                    if !bus.is_connected() {
                        return;
                    }
                    let status = manager.reply(bus, result, at);
                    if bus.is_connected() {
                        self.manager_update(at, status);
                    }
                } else if let Some(activity) = &mut self.activity {
                    let update = activity.reply(bus, call, result, at);
                    self.activity_update(at, update);
                }
            }
            None if bus.is_connected() => self.settle(at),
            None => {}
        }
    }

    fn signal(&mut self, bus: &mut impl SessionBusClient, signal: &BusSignal, at: Instant) {
        if let Some(activity) = &mut self.activity {
            let update = activity.signal(bus, signal, at);
            self.activity_update(at, update);
        }
        if bus.is_connected() {
            let status = self.manager.as_mut().and_then(|m| m.signal(signal, at));
            self.manager_update(at, status);
        }
    }

    fn activity_update(&mut self, at: Instant, observation: Option<Observation>) {
        let Some(observation) = observation else {
            return;
        };
        // Provider wakes carry no independent input. Only an observed watch
        // change supersedes a pull, and publication precedes its completion.
        let outcome = match &observation {
            Observation::Watch(Err(_)) => Some(PullOutcome::Failed),
            Observation::Watch(Ok(_)) | Observation::Input => Some(PullOutcome::Unchanged),
            _ => None,
        };
        (self.publish)(self.state.observe(at, observation));
        if let (Some(activity), Some(outcome)) = (&mut self.activity, outcome) {
            activity.finish(outcome);
        }
    }

    fn manager_update(&mut self, at: Instant, reading: Option<ManagerReading>) {
        let Some(reading) = reading else { return };
        let release =
            self.state.needs_pull() && matches!(reading, ManagerReading::IsInhibited(false));
        (self.publish)(self.state.observe(at, Observation::SessionManager(reading)));
        if release {
            if let Some(activity) = &mut self.activity {
                activity.released();
            }
        }
    }

    // Only settle after draining queued signals. Confirmed release invalidates
    // the measurement before it can enter the runner queue.
    fn settle(&mut self, at: Instant) {
        if let Some(snapshot) = self.manager.as_mut().and_then(|m| m.settle(at)) {
            self.manager_update(
                snapshot.observed_at,
                Some(ManagerReading::IsInhibited(snapshot.inhibited)),
            );
        }
        if !self.reconciling() {
            if let Some(activity) = &mut self.activity {
                activity.commit(self.state, at, self.pull_sink);
            }
        }
    }

    pub(super) fn disconnected(&mut self, at: Instant, error: SessionBusError) {
        let reason = reason(error);
        let loss = match (&self.activity, &self.manager) {
            (Some(_), Some(_)) => Observation::Disconnected(reason),
            (Some(_), None) => Observation::Watch(Err(reason)),
            (None, Some(_)) => Observation::SessionManager(ManagerReading::Unavailable(reason)),
            (None, None) => return,
        };
        (self.publish)(self.state.observe(at, loss));
        self.fail_query();
    }

    pub(super) fn fail_query(&mut self) {
        if let Some(activity) = &mut self.activity {
            activity.finish(PullOutcome::Failed);
        }
    }
}
