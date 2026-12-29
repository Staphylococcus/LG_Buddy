//! GNOME source capabilities and their lifetime across bus reconnects.
use super::mutter::DEFAULT_INTERVAL;
use super::state::GnomeState;
use super::worker::Connection;
use crate::inhibition::{InhibitionStatus, PushInhibition};
use crate::session::activity::{ActivityObservation, PullActivity, PushActivity};
use crate::session_bus::{new_session_bus_client, SessionBusClient, SessionBusError};
use crate::sources::desktop::{
    wait_for_retry, AdapterUpdate, PullOutcome, PullRequest, SourceAdapter, SourceId, UpdateSender,
    UpdateSink,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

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
            let mut connection = Connection::new(
                self.activity.as_deref(),
                self.inhibition.is_some(),
                now(),
                &mut state,
                &mut send,
                pull_sink,
            );
            let result = connect().and_then(|mut bus| connection.watch(&mut bus, stop, &now));
            if stop.load(Ordering::Acquire) {
                connection.fail_query();
                break;
            }
            if let Err(error) = result {
                connection.disconnected(now(), error);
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
    fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::Release);
    }

    fn fail_queued_query(&self) {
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

    pub(super) fn received_input(&self, at: Instant) {
        let mut requests = self.requests.lock().unwrap();
        if requests.input_from.is_some_and(|from| at >= from) {
            requests.input_from = None;
        }
    }

    pub(super) fn take_query(&self) -> Option<PullRequest> {
        self.requests.lock().unwrap().query.take()
    }
}
