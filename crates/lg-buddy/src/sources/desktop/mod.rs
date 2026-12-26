pub mod gnome;
pub mod kwin;
pub mod powerdevil;
pub mod wayland;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

use crate::inhibition::{InhibitionStatus, PullInhibition, PushInhibition};
use crate::session::activity::{ActivityObservation, PullActivity, PushActivity, WakeEvent};
use crate::session::SessionObservation;

/// Identity of one observation source, independent of the capabilities in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceId {
    Gnome,
    Wayland,
    Gamepad,
    PowerDevil,
    KWin,
}

/// One reconciled observation. Apply all changes before evaluating policy.
/// Omitted fields leave their contributions unchanged. The source timestamps
/// the observation, so delivery delays never change its time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterUpdate {
    pub source: SourceId,
    pub observed_at: Instant,
    pub activity: Option<ActivityObservation>,
    pub inhibition: Option<InhibitionStatus>,
    pub wake: Option<WakeEvent>,
}

impl AdapterUpdate {
    pub fn new(source: SourceId, observed_at: Instant) -> Self {
        Self {
            source,
            observed_at,
            activity: None,
            inhibition: None,
            wake: None,
        }
    }
}

/// The runner takes the selected handles before handing the source to one
/// worker. A missing handle means unsupported, not temporarily unavailable.
/// Only the owner runs the source and signals shutdown through `stop`.
pub trait SourceAdapter: Send {
    fn id(&self) -> SourceId;

    fn push_activity(&self) -> Option<Arc<dyn PushActivity>> {
        None
    }
    fn pull_activity(&self) -> Option<Arc<dyn PullActivity>> {
        None
    }
    fn push_inhibition(&self) -> Option<Arc<dyn PushInhibition>> {
        None
    }
    fn pull_inhibition(&self) -> Option<Arc<dyn PullInhibition>> {
        None
    }

    fn run(self: Box<Self>, updates: mpsc::Sender<AdapterUpdate>, stop: &AtomicBool);
}

/// Measurements travel through the update channel. The requester gets a
/// separate completion even when there was no change to publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullOutcome {
    Updated,
    Unchanged,
    Failed,
    Cancelled,
}

/// One asynchronous request. Check cancellation before publishing changes.
/// Consuming the request on completion prevents a second reply.
pub struct PullRequest {
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Sender<PullOutcome>,
}

impl PullRequest {
    pub fn new(cancelled: Arc<AtomicBool>) -> (Self, mpsc::Receiver<PullOutcome>) {
        let (reply, receiver) = mpsc::channel();
        (Self { cancelled, reply }, receiver)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn complete(self, outcome: PullOutcome) {
        let outcome = if self.is_cancelled() {
            PullOutcome::Cancelled
        } else {
            outcome
        };
        let _ = self.reply.send(outcome);
    }
}

pub(crate) type ActivityPublisher = Arc<dyn Fn(SessionObservation) + Send + Sync>;

/// Whether an adapter can currently observe activity. This is an assessment for
/// idle policy and diagnostics, never permission to deliver an observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActivityStatus {
    Available,
    Unavailable(String),
}

impl Default for ActivityStatus {
    fn default() -> Self {
        Self::Unavailable("activity monitoring has not started".to_string())
    }
}

impl ActivityStatus {
    fn unavailable(reason: impl std::fmt::Display) -> Self {
        Self::Unavailable(reason.to_string().chars().take(512).collect())
    }

    pub(crate) fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Runs for the application's lifetime. Connection recovery and protocol
/// validation stay inside the adapter; emitted observations are already valid.
pub(crate) trait ActivityAdapter: Send + Sync {
    fn run(&self, publish: ActivityPublisher, stop: &AtomicBool);
    fn status(&self) -> ActivityStatus;
}

fn wait_for_retry(stop: &AtomicBool) {
    for _ in 0..20 {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod contract_tests;

#[cfg(test)]
mod tests {
    use super::ActivityStatus;

    #[test]
    fn unavailable_diagnostics_are_bounded() {
        let ActivityStatus::Unavailable(reason) = ActivityStatus::unavailable("x".repeat(1000))
        else {
            panic!("expected unavailable status");
        };
        assert_eq!(reason.len(), 512);
    }
}
