//! Bridge the existing desktop protocol loops to runner-owned sources.
use super::gnome::{inhibition::GnomeInhibition, GnomeSource};
use super::wayland::WaylandSource;
use super::*;
use crate::inhibition::PushInhibitionAdapter;
use crate::session::activity::{ActivityState, ObservationMode};
use crate::session::inactivity::InactivityObservation;
use crate::session::SessionEvent;
use crate::session_bus::new_session_bus_client;
use std::sync::{Mutex, OnceLock};
use std::thread;

pub(crate) struct DesktopSource {
    id: SourceId,
    activity: Option<Arc<dyn ActivityAdapter>>,
    inhibition: Option<Arc<GnomeInhibition>>,
}

impl DesktopSource {
    pub(crate) fn gnome(activity: bool, inhibition: bool) -> Self {
        Self {
            id: SourceId::Gnome,
            activity: activity
                .then(|| Arc::new(GnomeSource::default()) as Arc<dyn ActivityAdapter>),
            inhibition: inhibition.then(|| Arc::new(GnomeInhibition::default())),
        }
    }

    pub(crate) fn wayland(source: WaylandSource) -> Self {
        Self {
            id: SourceId::Wayland,
            activity: Some(Arc::new(source)),
            inhibition: None,
        }
    }
}

struct DesktopPush(Arc<dyn ActivityAdapter>);
impl PushActivity for DesktopPush {
    fn is_available(&self) -> bool {
        self.0.status().is_available()
    }
}

pub(crate) fn desktop_update(
    id: SourceId,
    observation: SessionObservation,
) -> Option<AdapterUpdate> {
    let (observed_at, wake) = match observation {
        SessionObservation::Inactivity {
            observation,
            observed_at,
            ..
        } => (
            observed_at,
            match observation {
                InactivityObservation::DesktopActivityObserved
                | InactivityObservation::UserActivityObserved => WakeEvent::IndependentInput,
                InactivityObservation::ProviderActive => WakeEvent::ProviderActive,
                InactivityObservation::WakeRequested => WakeEvent::WakeRequested,
            },
        ),
        SessionObservation::Event {
            event, observed_at, ..
        } => (
            observed_at,
            match event {
                SessionEvent::Active => WakeEvent::ProviderActive,
                SessionEvent::WakeRequested => WakeEvent::WakeRequested,
                // Native idle is observational. Logind owns lock and lifecycle events.
                _ => return None,
            },
        ),
    };
    let mut update = AdapterUpdate::new(id, observed_at);
    update.wake = Some(wake);
    Some(update)
}

impl SourceAdapter for DesktopSource {
    fn id(&self) -> SourceId {
        self.id
    }
    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        Some(Arc::new(DesktopPush(self.activity.clone()?)))
    }
    fn push_inhibition(&self) -> Option<Arc<dyn PushInhibition>> {
        Some(self.inhibition.clone()?)
    }

    fn run(self: Box<Self>, updates: UpdateSender, stop: &AtomicBool) {
        let Self {
            id,
            activity,
            inhibition,
        } = *self;
        std::thread::scope(|scope| {
            if let Some(inhibition) = inhibition {
                inhibition.publish_to(updates.clone());
                scope.spawn(move || inhibition.run(stop));
            }
            if let Some(activity) = activity {
                let input = updates.clone();
                activity.run(
                    Arc::new(move |observation| {
                        if let Some(update) = desktop_update(id, observation) {
                            let _ = input.send(update);
                        }
                    }),
                    &|status| {
                        let mut update = AdapterUpdate::new(id, Instant::now());
                        update.activity = Some(match status {
                            ActivityStatus::Available => ActivityObservation::Available {
                                state: ActivityState::Unknown,
                                mode: ObservationMode::Push,
                            },
                            ActivityStatus::Unavailable(reason) => {
                                ActivityObservation::Unavailable(reason)
                            }
                        });
                        let _ = updates.send(update);
                    },
                    stop,
                );
            }
        });
    }
}

// The gate has one current attempt. A cancelled request must never occupy
// the only pending slot while the worker finishes a previous D-Bus read.
#[derive(Default)]
struct Requests {
    pending: Mutex<Option<PullRequest>>,
    worker: OnceLock<thread::Thread>,
}

impl PullInhibition for Requests {
    fn is_available(&self) -> bool {
        true
    }

    fn query(&self, request: PullRequest) {
        let replaced = self
            .pending
            .lock()
            .expect("pending inhibition request")
            .replace(request);
        if let Some(old) = replaced {
            old.complete(PullOutcome::Cancelled);
        }
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }
}

pub(crate) struct KdeSource {
    id: SourceId,
    requests: Arc<Requests>,
}

impl KdeSource {
    pub(crate) fn new(id: SourceId) -> Self {
        Self {
            id,
            requests: Arc::default(),
        }
    }

    pub(crate) fn take_request(&self) -> Option<PullRequest> {
        self.requests
            .pending
            .lock()
            .expect("pending inhibition request")
            .take()
    }
}

impl SourceAdapter for KdeSource {
    fn id(&self) -> SourceId {
        self.id
    }
    fn pull_inhibition(&self) -> Option<Arc<dyn PullInhibition>> {
        Some(self.requests.clone())
    }

    fn run(self: Box<Self>, updates: UpdateSender, stop: &AtomicBool) {
        self.requests
            .worker
            .set(thread::current())
            .expect("one worker per source");
        let mut owner = None;
        while !stop.load(Ordering::Acquire) {
            let Some(request) = self.take_request() else {
                thread::park();
                continue;
            };
            if request.is_cancelled() {
                continue;
            }
            let result = new_session_bus_client().and_then(|mut bus| match self.id {
                SourceId::PowerDevil => powerdevil::read(&mut bus, request.cancellation()),
                SourceId::KWin => kwin::read(&mut bus, request.cancellation()),
                _ => unreachable!(),
            });
            let publish = |at, status| {
                let mut update = AdapterUpdate::new(self.id, at);
                update.inhibition = Some(status);
                request.publish(updates.as_ref(), update)
            };
            let (next, at, status) = match result {
                Ok(Some((next, inhibited, at))) => {
                    // A clear reading from another owner is not a release.
                    if owner.as_ref().is_some_and(|old| old != &next) {
                        let _ = publish(at, InhibitionStatus::Unavailable("owner changed".into()));
                    }
                    (
                        Some(next),
                        at,
                        if inhibited {
                            InhibitionStatus::Inhibited
                        } else {
                            InhibitionStatus::Clear
                        },
                    )
                }
                Ok(None) => (None, Instant::now(), InhibitionStatus::Absent),
                Err(err) => (
                    None,
                    Instant::now(),
                    InhibitionStatus::Unavailable(err.to_string()),
                ),
            };
            if publish(at, status).is_err() {
                break;
            }
            owner = next;
            request.complete(PullOutcome::Updated);
        }
    }
}
