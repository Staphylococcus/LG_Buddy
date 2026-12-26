//! Bounded, timestamped observations from application-lifetime activity adapters.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::sources::desktop::{AdapterUpdate, PullOutcome, PullRequest, SourceId};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

    pub(crate) fn contains(&self, source: SourceId) -> bool {
        self.sources.contains_key(&source)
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
            // The reporting source may have queued this input before we replaced its watch.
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

/// Runner-local burst collection. Only stand-alone native wakes coalesce.
/// Keep updates with readings or pull evidence intact and in FIFO order.
#[derive(Default)]
pub(crate) struct ActivityContributions {
    latest: BTreeMap<(SourceId, WakeEvent), Instant>,
    pending: BTreeMap<(SourceId, WakeEvent), AdapterUpdate>,
}

impl ActivityContributions {
    pub(crate) fn collect(&mut self, update: &AdapterUpdate) -> bool {
        let Some(event) = update.wake else {
            return false;
        };
        if !matches!(update.source, SourceId::Gnome | SourceId::Wayland) {
            return false;
        }
        let key = (update.source, event);
        let newer = self
            .latest
            .get(&key)
            .is_none_or(|&at| update.observed_at > at);
        if newer {
            self.latest.insert(key, update.observed_at);
        }
        if update.activity.is_some() || update.inhibition.is_some() || update.pull.is_some() {
            return false;
        }
        if newer {
            self.pending.insert(key, update.clone());
        }
        true
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn drain(&mut self) -> Vec<AdapterUpdate> {
        let mut observations: Vec<_> = std::mem::take(&mut self.pending).into_values().collect();
        observations.sort_by_key(|update| update.observed_at);
        observations
    }

    pub(crate) fn latest_activity(&self, source: SourceId) -> Option<Instant> {
        self.latest
            .iter()
            .filter_map(|(&(id, _), &at)| (id == source).then_some(at))
            .max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SourceId::{Gnome, Wayland};

    fn input(id: SourceId, at: Instant) -> AdapterUpdate {
        let mut update = AdapterUpdate::new(id, at);
        update.wake = Some(WakeEvent::IndependentInput);
        update
    }

    #[test]
    fn overlapping_sources_preserve_times_and_do_not_overwrite_newer_input() {
        let mut sources = ActivityContributions::default();
        let start = Instant::now();
        let latest = start + Duration::from_secs(1);
        assert!(sources.collect(&input(Gnome, latest)));
        assert!(sources.collect(&input(Gnome, start)));
        assert!(sources.collect(&input(Wayland, latest)));
        assert_eq!(
            sources.drain(),
            vec![input(Gnome, latest), input(Wayland, latest)]
        );
        assert!(sources.drain().is_empty());
        assert!(sources.collect(&input(Gnome, start)));
        assert!(sources.drain().is_empty());
        assert_eq!(sources.latest_activity(Gnome), Some(latest));
    }

    #[test]
    fn first_observation_is_delivered_without_registration_or_readiness() {
        let mut sources = ActivityContributions::default();
        let update = input(Wayland, Instant::now());
        assert!(sources.collect(&update));
        assert_eq!(sources.drain(), vec![update]);
    }
}

#[cfg(test)]
mod facade_tests;
