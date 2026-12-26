//! Bounded, timestamped observations from application-lifetime activity adapters.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sources::desktop::{AdapterUpdate, PullOutcome, PullRequest, SourceId};

use super::inactivity::InactivityObservation;
use super::{SessionEvent, SessionObservation};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Active,
    LastActiveAt(Instant),
    /// The source has no valid reading, even if it can still observe input.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationMode {
    Push,
    PushWithPull,
}

/// A change of mode alone is an observation. Neither state nor mode implies
/// that independent input occurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityObservation {
    Available {
        state: ActivityState,
        mode: ObservationMode,
    },
    Unavailable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeEvent {
    IndependentInput,
    ProviderActive,
    WakeRequested,
}

/// Controls for a source that publishes activity through adapter updates.
/// Continuous input streams need no extra registration for a one-shot request.
pub trait PushActivity: Send + Sync {
    fn is_available(&self) -> bool;

    fn set_idle_interval(&self, _interval: Duration) {}
    fn watch_next_input(&self, _not_before: Instant) {}
    fn cancel_input_watch(&self) {}
}

/// Request a fresh measurement through the same reconciliation path as push.
pub trait PullActivity: Send + Sync {
    fn is_available(&self) -> bool;
    fn query(&self, request: PullRequest);
}

/// The runner supplies only the activity handles it selected for each source.
#[derive(Default)]
pub struct ActivityCapabilities {
    pub push: Option<Arc<dyn PushActivity>>,
    pub pull: Option<Arc<dyn PullActivity>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ActivityEvaluation {
    pub latest_activity: Option<Instant>,
    pub needs_pull: bool,
    pub native_available: bool,
}

/// Forward the event once, even when it also satisfies an input request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeObservation {
    pub source: SourceId,
    pub observed_at: Instant,
    pub event: WakeEvent,
    pub fulfills_watch: bool,
}

struct Participant {
    handles: ActivityCapabilities,
    reading: ActivityObservation,
    watching: bool,
}

impl Participant {
    fn pull(&self) -> Option<&dyn PullActivity> {
        match self.reading {
            ActivityObservation::Available {
                mode: ObservationMode::PushWithPull,
                ..
            } => self
                .handles
                .pull
                .as_deref()
                .filter(|pull| pull.is_available()),
            _ => None,
        }
    }

    fn sync_watch(&mut self, threshold: Option<Instant>) {
        let Some(push) = &self.handles.push else {
            return;
        };
        let desired = threshold.filter(|_| {
            matches!(self.reading, ActivityObservation::Available { .. }) && push.is_available()
        });
        match (self.watching, desired) {
            (false, Some(at)) => push.watch_next_input(at),
            (true, None) => push.cancel_input_watch(),
            _ => return,
        }
        self.watching = desired.is_some();
    }
}

#[derive(Default)]
struct PendingQuery {
    cancelled: Arc<AtomicBool>,
    replies: Vec<(SourceId, mpsc::Receiver<PullOutcome>)>,
    results: BTreeMap<SourceId, PullOutcome>,
}

/// The runner applies reconciled observations here before evaluating policy.
pub struct Activity {
    sources: BTreeMap<SourceId, Participant>,
    pending: Option<PendingQuery>,
    watch: Option<Instant>,
}

impl Activity {
    pub fn new(sources: impl IntoIterator<Item = (SourceId, ActivityCapabilities)>) -> Self {
        let sources = sources
            .into_iter()
            .filter(|(_, handles)| handles.push.is_some() || handles.pull.is_some())
            .map(|(id, handles)| {
                (
                    id,
                    Participant {
                        handles,
                        reading: ActivityObservation::Available {
                            state: ActivityState::Unknown,
                            mode: ObservationMode::Push,
                        },
                        watching: false,
                    },
                )
            })
            .collect();
        Self {
            sources,
            pending: None,
            watch: None,
        }
    }

    /// Push and pull replace the same reading. A wake has its own timestamp
    /// and never needs to wait for a reading or a readiness report.
    pub fn apply(&mut self, update: &AdapterUpdate) -> Option<WakeObservation> {
        let source = self.sources.get_mut(&update.source)?;
        if let Some(reading) = &update.activity {
            source.reading = reading.clone();
        }
        let fulfills_watch = update.wake == Some(WakeEvent::IndependentInput)
            && self.watch.is_some_and(|at| update.observed_at >= at);
        if fulfills_watch {
            // The one-shot at the reporting source has already fired.
            source.watching = false;
            self.cancel_input_watch();
        } else if update.activity.is_some() && self.watch.is_some() {
            source.sync_watch(self.watch);
        }
        Some(WakeObservation {
            source: update.source,
            observed_at: update.observed_at,
            event: update.wake?,
            fulfills_watch,
        })
    }

    pub fn evaluate(&self, now: Instant) -> ActivityEvaluation {
        let mut result = ActivityEvaluation::default();
        for (id, source) in &self.sources {
            let ActivityObservation::Available { state, .. } = source.reading else {
                continue;
            };
            let needs_pull = source.pull().is_some();
            result.needs_pull |= needs_pull;
            if matches!(id, SourceId::Gnome | SourceId::Wayland) {
                result.native_available |= needs_pull
                    || source
                        .handles
                        .push
                        .as_ref()
                        .is_some_and(|push| push.is_available());
            }
            let at = match state {
                ActivityState::Active => now,
                ActivityState::LastActiveAt(at) => at,
                ActivityState::Unknown => continue,
            };
            result.latest_activity = result.latest_activity.max(Some(at));
        }
        result
    }

    /// Start one batch without blocking on protocol I/O.
    pub fn query(&mut self) {
        self.cancel_query();
        let mut pending = PendingQuery::default();
        for (&id, source) in &self.sources {
            if let Some(pull) = source.pull() {
                let (request, reply) = PullRequest::new(Arc::clone(&pending.cancelled));
                pending.replies.push((id, reply));
                pull.query(request);
            }
        }
        self.pending = Some(pending);
    }

    /// Return a completed batch once. Only adapter updates change readings.
    pub fn take_query_result(&mut self) -> Option<BTreeMap<SourceId, PullOutcome>> {
        let pending = self.pending.as_mut()?;
        pending.replies.retain(|(source, reply)| {
            let result = match reply.try_recv() {
                Ok(outcome) => outcome,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => PullOutcome::Failed,
            };
            pending.results.insert(*source, result);
            false
        });
        if !pending.replies.is_empty() {
            return None;
        }
        self.pending.take().map(|query| query.results)
    }

    pub fn cancel_query(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancelled.store(true, Ordering::Release);
        }
    }

    pub fn set_idle_interval(&self, interval: Duration) {
        for push in self
            .sources
            .values()
            .filter_map(|s| s.handles.push.as_ref())
        {
            push.set_idle_interval(interval);
        }
    }

    pub fn watch_next_input(&mut self, not_before: Instant) {
        if self.watch != Some(not_before) {
            self.cancel_input_watch();
            self.watch = Some(not_before);
        }
        for source in self.sources.values_mut() {
            source.sync_watch(self.watch);
        }
    }

    pub fn cancel_input_watch(&mut self) {
        if self.watch.take().is_some() {
            for source in self.sources.values_mut() {
                source.sync_watch(None);
            }
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.cancel_query();
        self.cancel_input_watch();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ActivitySource {
    Gnome,
    Wayland,
}

impl ActivitySource {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Gnome => "gnome",
            Self::Wayland => "wayland",
        }
    }
}

#[derive(Debug, Default)]
struct Contribution {
    latest: [Option<Instant>; 3],
    pending: [Option<(InactivityObservation, Instant)>; 3],
}

#[derive(Debug, Default)]
pub(crate) struct ActivityContributions {
    sources: Mutex<BTreeMap<ActivitySource, Contribution>>,
}

impl ActivityContributions {
    pub(crate) fn publish(&self, source: ActivitySource, observation: SessionObservation) {
        let (kind, at) = match observation {
            SessionObservation::Inactivity {
                observation,
                observed_at,
                ..
            } => (observation, observed_at),
            SessionObservation::Event {
                event, observed_at, ..
            } => match event {
                SessionEvent::Active => (InactivityObservation::ProviderActive, observed_at),
                SessionEvent::WakeRequested => (InactivityObservation::WakeRequested, observed_at),
                // Native idle is never a blanking authority. Lock and lifecycle
                // observations have their independent sources in the runner.
                _ => return,
            },
        };
        let index = match kind {
            InactivityObservation::DesktopActivityObserved
            | InactivityObservation::UserActivityObserved => 0,
            InactivityObservation::ProviderActive => 1,
            InactivityObservation::WakeRequested => 2,
        };
        let mut sources = self.sources.lock().expect("activity sources");
        let state = sources.entry(source).or_default();
        if state.latest[index].is_none_or(|latest| at > latest) {
            state.latest[index] = Some(at);
            state.pending[index] = Some((kind, at));
        }
    }

    pub(crate) fn drain(&self) -> Vec<(ActivitySource, InactivityObservation, Instant)> {
        let mut observations = Vec::new();
        for (&source, state) in self.sources.lock().expect("activity sources").iter_mut() {
            for slot in &mut state.pending {
                if let Some((observation, at)) = slot.take() {
                    observations.push((source, observation, at));
                }
            }
        }
        observations.sort_by_key(|(_, _, at)| *at);
        observations
    }

    pub(crate) fn latest_activity(&self, source: ActivitySource) -> Option<Instant> {
        self.sources
            .lock()
            .expect("activity sources")
            .get(&source)
            .and_then(|state| state.latest.iter().flatten().max().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventSource;
    use std::time::Duration;

    fn input(at: Instant) -> SessionObservation {
        SessionObservation::Inactivity {
            observation: InactivityObservation::DesktopActivityObserved,
            source: EventSource::DesktopSession,
            observed_at: at,
        }
    }

    #[test]
    fn overlapping_sources_preserve_times_and_do_not_overwrite_newer_input() {
        let sources = ActivityContributions::default();
        let start = Instant::now();
        let latest = start + Duration::from_secs(1);
        sources.publish(ActivitySource::Gnome, input(latest));
        sources.publish(ActivitySource::Gnome, input(start));
        sources.publish(ActivitySource::Wayland, input(latest));
        assert_eq!(
            sources.drain(),
            vec![
                (
                    ActivitySource::Gnome,
                    InactivityObservation::DesktopActivityObserved,
                    latest
                ),
                (
                    ActivitySource::Wayland,
                    InactivityObservation::DesktopActivityObserved,
                    latest
                ),
            ]
        );
        assert!(sources.drain().is_empty());
        sources.publish(ActivitySource::Gnome, input(start));
        assert!(sources.drain().is_empty());
        assert_eq!(sources.latest_activity(ActivitySource::Gnome), Some(latest));
    }

    #[test]
    fn first_observation_is_delivered_without_registration_or_readiness() {
        let sources = ActivityContributions::default();
        let at = Instant::now();
        sources.publish(ActivitySource::Wayland, input(at));
        assert_eq!(
            sources.drain(),
            vec![(
                ActivitySource::Wayland,
                InactivityObservation::DesktopActivityObserved,
                at,
            )]
        );
    }
}

#[cfg(test)]
mod facade_tests;
