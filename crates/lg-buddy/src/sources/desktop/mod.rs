pub mod gnome;
pub mod kwin;
pub mod powerdevil;
pub(crate) mod runtime;
pub mod wayland;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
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
    pub(crate) pull: Option<PullObservation>,
}

impl AdapterUpdate {
    pub fn new(source: SourceId, observed_at: Instant) -> Self {
        Self {
            source,
            observed_at,
            activity: None,
            inhibition: None,
            wake: None,
            pull: None,
        }
    }
}

/// Enqueue directly into the owner's channel. A pull's completion can only
/// follow publication, including when the bounded runner queue is full.
pub trait UpdateSink: Send + Sync {
    fn send(&self, update: AdapterUpdate) -> Result<(), mpsc::SendError<AdapterUpdate>>;

    /// Wait for capacity before calling PullRequest::commit.
    fn send_pull(
        &self,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<(), mpsc::SendError<AdapterUpdate>>;

    /// A shared event loop must keep processing signals while the queue is
    /// full. Return the commit decision, or Full to retry the same observation.
    fn try_send_pull(
        &self,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<bool, mpsc::TrySendError<AdapterUpdate>>;
}

impl UpdateSink for mpsc::Sender<AdapterUpdate> {
    fn send(&self, update: AdapterUpdate) -> Result<(), mpsc::SendError<AdapterUpdate>> {
        mpsc::Sender::send(self, update)
    }

    fn send_pull(
        &self,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<(), mpsc::SendError<AdapterUpdate>> {
        request
            .commit(update, |update| self.send(update))
            .map(|_| ())
    }

    fn try_send_pull(
        &self,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<bool, mpsc::TrySendError<AdapterUpdate>> {
        request
            .commit(update, |update| self.send(update))
            .map_err(|error| mpsc::TrySendError::Disconnected(error.0))
    }
}

pub type UpdateSender = Arc<dyn UpdateSink>;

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

    fn run(self: Box<Self>, updates: UpdateSender, stop: &AtomicBool);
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

/// A source serializes its observations on the runner's FIFO. A single
/// request can publish several updates before its one completion.
#[derive(Default)]
pub(crate) struct PullSeries {
    next: u64,
    published: Arc<Mutex<Publications>>,
    applied: u64,
}

#[derive(Default)]
struct Publications {
    last_request: Option<PullId>,
    count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PullId(u64);

/// Keep the relationship to the preceding reading with the observation.
/// Later requests can complete before the runner delivers this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PullObservation {
    pub id: PullId,
    pub continuous: bool,
}

impl PullSeries {
    pub(crate) fn request(
        &mut self,
        cancelled: Arc<AtomicBool>,
        continuous: bool,
    ) -> (PullId, PullRequest, mpsc::Receiver<PullOutcome>) {
        self.next += 1;
        let (mut request, reply) = PullRequest::new(cancelled);
        let id = PullId(self.next);
        request.tracking = Some((
            PullObservation { id, continuous },
            Arc::clone(&self.published),
        ));
        (id, request, reply)
    }

    pub(crate) fn published_by(&self, id: PullId) -> bool {
        self.published.lock().unwrap().last_request == Some(id)
    }

    pub(crate) fn record_delivery(&mut self) {
        self.applied += 1;
    }

    pub(crate) fn caught_up(&self) -> bool {
        self.applied == self.published.lock().unwrap().count
    }
}

/// One asynchronous request. Check cancellation before publishing changes.
/// Consuming the request on completion prevents a second reply.
pub struct PullRequest {
    tracking: Option<(PullObservation, Arc<Mutex<Publications>>)>,
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Sender<PullOutcome>,
}

impl PullRequest {
    pub fn new(cancelled: Arc<AtomicBool>) -> (Self, mpsc::Receiver<PullOutcome>) {
        let (reply, receiver) = mpsc::channel();
        (
            Self {
                tracking: None,
                cancelled,
                reply,
            },
            receiver,
        )
    }

    /// Skip late answers after cancellation. Once the runner has the update
    /// in its queue, cancelling the reply cannot retract that observation.
    pub fn publish(
        &self,
        updates: &dyn UpdateSink,
        update: AdapterUpdate,
    ) -> Result<(), mpsc::SendError<AdapterUpdate>> {
        if self.is_cancelled() {
            return Ok(());
        }
        updates.send_pull(self, update)
    }

    /// The sink has space now. Keep insertion and accounting together so
    /// cancellation sees either the whole publication or none of it.
    /// Return false if cancellation won while the sink waited.
    pub fn commit(
        &self,
        mut update: AdapterUpdate,
        enqueue: impl FnOnce(AdapterUpdate) -> Result<(), mpsc::SendError<AdapterUpdate>>,
    ) -> Result<bool, mpsc::SendError<AdapterUpdate>> {
        let publication = self.tracking.as_ref().map(|(pull, published)| {
            update.pull = Some(*pull);
            (pull.id, published.lock().unwrap())
        });
        if self.is_cancelled() {
            return Ok(false);
        }
        enqueue(update)?;
        if let Some((id, mut published)) = publication {
            published.last_request = Some(id);
            published.count += 1;
        }
        Ok(true)
    }

    pub(crate) fn cancellation(&self) -> &AtomicBool {
        &self.cancelled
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
    fn run(
        &self,
        publish: ActivityPublisher,
        status_changed: &dyn Fn(ActivityStatus),
        stop: &AtomicBool,
    );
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
