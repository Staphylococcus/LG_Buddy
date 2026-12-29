//! Inhibition capabilities are independent of activity tracking. Push reads
//! maintained permission; pull requests current permission. Neither acts on TVs.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{Config, ScreenHonorIdleInhibitorsPolicy};
use crate::sources::desktop::{
    AdapterUpdate, PullId, PullOutcome, PullRequest, PullSeries, SourceId,
};

/// Runner-owned sources publish inhibition changes in `AdapterUpdate`.
/// This handle only reports whether the capability is available.
pub trait PushInhibition: Send + Sync {
    fn is_available(&self) -> bool;
}

/// Publish changes with `request.publish(...)` before completing the request.
pub trait PullInhibition: Send + Sync {
    fn is_available(&self) -> bool;
    fn query(&self, request: PullRequest);
}

/// The runner owns each source and supplies its selected inhibition handles.
#[derive(Default)]
pub struct InhibitionCapabilities {
    pub push: Option<Arc<dyn PushInhibition>>,
    pub pull: Option<Arc<dyn PullInhibition>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InhibitionPreferenceDiagnostics {
    pub honoring: ScreenHonorIdleInhibitorsPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InhibitionPreferenceEvaluation {
    /// Overrides source restrictions and release delay, never activity eligibility.
    /// This is an override, not a third permission to AND with the source sections.
    pub bypass_inhibition: bool,
    pub diagnostics: InhibitionPreferenceDiagnostics,
}

/// Evaluate the preference from the runtime's loaded configuration, without
/// source queries or retained state. Disabled honoring bypasses inhibition;
/// enabled honoring leaves source permission and release delay to the reconciler.
///
/// Settings apply through a screen-service restart. A new runtime evaluates its
/// newly loaded Config; old attempts cannot survive that process boundary. For
/// an in-process reload, the reconciler must cancel the pending attempt before
/// using the new configuration and must not reuse this result across attempts.
pub fn evaluate_inhibition_preference(config: &Config) -> InhibitionPreferenceEvaluation {
    let honoring = config.screen_honor_idle_inhibitors;
    InhibitionPreferenceEvaluation {
        bypass_inhibition: !honoring.is_enabled(),
        diagnostics: InhibitionPreferenceDiagnostics { honoring },
    }
}

/// Only observed inhibition denies permission; other statuses are diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InhibitionStatus {
    Absent,
    Unavailable(String),
    Clear,
    Inhibited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InhibitionDiagnostics {
    pub source: &'static str,
    pub status: InhibitionStatus,
    /// Time of the last confirmed state query, not the time diagnostics are read.
    pub observed_at: Option<Instant>,
    /// Last observed inhibited -> clear transition. Repeated clear queries and
    /// recovery after source loss do not create a release.
    pub last_release_at: Option<Instant>,
}

/// Permission and diagnostics captured together from the same observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InhibitionEvaluation {
    pub allowed: bool,
    pub diagnostics: InhibitionDiagnostics,
}

/// A source-owned worker maintains the capability; evaluating it is a quick
/// local read. Connection recovery and event ordering stay inside the adapter.
pub trait PushInhibitionAdapter: Send + Sync {
    fn run(&self, stop: &AtomicBool);
    fn evaluate(&self) -> InhibitionEvaluation;
}

/// A source-owned, blocking check, suitable for execution on a worker. Each call
/// queries current state; it never returns cached permission. Exclusive access
/// orders requests, and cancellation discards the reply rather than granting a
/// verdict. Protocol I/O and owner validation remain inside the adapter.
pub trait PullInhibitionAdapter: Send {
    fn query(&mut self, cancelled: &AtomicBool) -> Option<InhibitionEvaluation>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InhibitionSectionEvaluation {
    pub allowed: bool,
    pub contributions: Vec<InhibitionEvaluation>,
}

impl InhibitionSectionEvaluation {
    fn from_readings(readings: impl Iterator<Item = InhibitionEvaluation>) -> Self {
        let contributions: Vec<_> = readings.collect();
        Self {
            allowed: contributions.iter().all(|result| result.allowed),
            contributions,
        }
    }
}

/// Combine independent inhibition capabilities. Evaluate every contributor so
/// diagnostics describe the same evaluation, even when an earlier source denies.
pub fn evaluate_push_inhibition(
    adapters: &[&dyn PushInhibitionAdapter],
) -> InhibitionSectionEvaluation {
    InhibitionSectionEvaluation::from_readings(adapters.iter().map(|adapter| adapter.evaluate()))
}

/// Query every pull contributor for this attempt, including when another
/// denies permission. Run on a worker: cancellation is checked between bounded
/// adapter calls and before returning. A cancelled attempt has no verdict, and
/// completed permission must not be reused for a later blank attempt.
pub fn evaluate_pull_inhibition(
    adapters: &mut [&mut dyn PullInhibitionAdapter],
    cancelled: &AtomicBool,
) -> Option<InhibitionSectionEvaluation> {
    let mut contributions = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        if cancelled.load(Ordering::SeqCst) {
            return None;
        }
        contributions.push(adapter.query(cancelled)?);
    }
    if cancelled.load(Ordering::SeqCst) {
        return None;
    }
    Some(InhibitionSectionEvaluation {
        allowed: contributions.iter().all(|result| result.allowed),
        contributions,
    })
}

/// The Boolean gate and its supporting evidence, captured together. A missing
/// section was not evaluated on this call (bypass, pending work or retry delay).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlankingEvaluation {
    pub evaluated_at: Instant,
    pub can_blank: bool,
    pub preference: InhibitionPreferenceEvaluation,
    pub push: Option<InhibitionSectionEvaluation>,
    pub pull: Option<InhibitionSectionEvaluation>,
    pub checking: bool,
    pub release_not_before: Option<Instant>,
}

fn reconcile(
    preference: InhibitionPreferenceEvaluation,
    push: Option<InhibitionSectionEvaluation>,
    pull: Option<InhibitionSectionEvaluation>,
    release_delay: Duration,
    now: Instant,
    checking: bool,
) -> BlankingEvaluation {
    // Per-source history already distinguishes a release from a clear poll or
    // recovery. Do not infer another transition from aggregate permission.
    let release_not_before = push
        .iter()
        .chain(pull.iter())
        .flat_map(|section| &section.contributions)
        .filter_map(|result| result.diagnostics.last_release_at)
        .max()
        .and_then(|released_at| released_at.checked_add(release_delay));
    let can_blank = preference.bypass_inhibition
        || (push.as_ref().is_some_and(|section| section.allowed)
            && pull.as_ref().is_some_and(|section| section.allowed)
            && release_not_before.is_none_or(|deadline| now >= deadline));
    BlankingEvaluation {
        evaluated_at: now,
        can_blank,
        preference,
        push,
        pull,
        checking,
        release_not_before,
    }
}

// Compatibility with the blocking adapters until the runner switches to handles.
struct WorkerRequest {
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Sender<Option<InhibitionSectionEvaluation>>,
}

struct Workers {
    push: Vec<Arc<dyn PushInhibitionAdapter>>,
    requests: Option<mpsc::SyncSender<WorkerRequest>>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.requests.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

struct Participant {
    handles: InhibitionCapabilities,
    state: InhibitionState,
    pulls: PullSeries,
    last_reading: Option<PullId>,
    // Only affects the next request. Published observations carry their own copy.
    continuous: bool,
}

struct Measurement {
    id: PullId,
    reply: mpsc::Receiver<PullOutcome>,
    outcome: Option<PullOutcome>,
}

impl Measurement {
    fn poll(&mut self, source: &mut Participant) -> Result<PullOutcome, mpsc::TryRecvError> {
        if let Some(outcome) = self.outcome {
            return Ok(outcome);
        }
        let outcome = self.reply.try_recv()?;
        self.outcome = Some(outcome);
        source.continuous = matches!(outcome, PullOutcome::Updated | PullOutcome::Unchanged);
        Ok(outcome)
    }
}

enum Replies {
    Worker {
        reply: mpsc::Receiver<Option<InhibitionSectionEvaluation>>,
        push: InhibitionSectionEvaluation,
    },
    Sources(BTreeMap<SourceId, Measurement>),
}

struct PendingCheck {
    cancelled: Arc<AtomicBool>,
    replies: Replies,
}

impl PendingCheck {
    fn cancel(mut self, sources: &mut BTreeMap<SourceId, Participant>) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Replies::Sources(measurements) = &mut self.replies {
            for (&id, measurement) in measurements {
                let source = sources.get_mut(&id).unwrap();
                // A reply may already be ready even if the gate hasn't polled it.
                // Only interrupted reads break the sequence of observations.
                if measurement.poll(source).is_err() {
                    source.continuous = source.pulls.published_by(measurement.id);
                }
            }
        }
    }

    fn worker_push_changed(&self, current: &InhibitionSectionEvaluation) -> bool {
        // Only the old workers require polling. Runner updates invalidate in apply().
        let Replies::Worker { push, .. } = &self.replies else {
            return false;
        };
        push.contributions
            .iter()
            .zip(&current.contributions)
            .any(|(old, new)| {
                old.allowed != new.allowed
                    || old.diagnostics.status != new.diagnostics.status
                    || old.diagnostics.last_release_at != new.diagnostics.last_release_at
            })
    }

    fn try_finish(
        &mut self,
        sources: &mut BTreeMap<SourceId, Participant>,
    ) -> Result<Option<InhibitionSectionEvaluation>, mpsc::TryRecvError> {
        let measurements = match &mut self.replies {
            Replies::Worker { reply, .. } => return reply.try_recv(),
            Replies::Sources(measurements) => measurements,
        };
        let mut waiting = false;
        for (&id, measurement) in measurements.iter_mut() {
            let source = sources.get_mut(&id).unwrap();
            match measurement.poll(source) {
                Ok(PullOutcome::Cancelled) => return Ok(None),
                Ok(PullOutcome::Updated) => waiting |= source.last_reading != Some(measurement.id),
                Ok(PullOutcome::Unchanged | PullOutcome::Failed) => {}
                Err(mpsc::TryRecvError::Empty) => waiting = true,
                Err(error) => return Err(error),
            }
        }
        if waiting {
            return Err(mpsc::TryRecvError::Empty);
        }
        let section = pull_section(sources, measurements).ok_or(mpsc::TryRecvError::Empty)?;
        Ok(Some(section))
    }
}

fn pull_section(
    sources: &BTreeMap<SourceId, Participant>,
    measurements: &BTreeMap<SourceId, Measurement>,
) -> Option<InhibitionSectionEvaluation> {
    // Even an unavailable handle or a failed replacement can have an earlier
    // release in the runner's queue. Only apply() advances observation history.
    if sources.values().any(|source| !source.pulls.caught_up()) {
        return None;
    }
    let readings = sources
        .iter()
        .filter(|(_, source)| source.handles.pull.is_some())
        .map(|(id, source)| {
            let mut reading = source.state.evaluate();
            let failure = match measurements.get(id) {
                None => Some("inhibition check unavailable"),
                Some(check)
                    if check.outcome == Some(PullOutcome::Failed)
                        && source.last_reading != Some(check.id) =>
                {
                    Some("inhibition check failed")
                }
                _ => None,
            };
            if let Some(reason) = failure {
                reading.allowed = true;
                reading.diagnostics.status = InhibitionStatus::Unavailable(reason.into());
            }
            reading
        });
    Some(InhibitionSectionEvaluation::from_readings(readings))
}

/// Long-lived inhibition subsystem. The caller polls a quick Boolean gate only
/// when idle, and cancels the attempt when activity or runtime eligibility changes.
/// No protocol I/O runs on that caller's thread.
pub struct Inhibition {
    preference: InhibitionPreferenceEvaluation,
    release_delay: Duration,
    sources: BTreeMap<SourceId, Participant>,
    legacy: Option<Workers>,
    pending: Option<PendingCheck>,
    retry_at: Option<Instant>,
    diagnostics: Option<BlankingEvaluation>,
    completed_diagnostics: Option<BlankingEvaluation>,
}

impl Inhibition {
    const RETRY_INTERVAL: Duration = Duration::from_secs(1);

    pub fn from_capabilities(
        config: &Config,
        release_delay: Duration,
        sources: impl IntoIterator<Item = (SourceId, InhibitionCapabilities)>,
    ) -> Self {
        let sources = sources
            .into_iter()
            .filter(|(_, handles)| handles.push.is_some() || handles.pull.is_some())
            .map(|(id, handles)| {
                let name = match id {
                    SourceId::Gnome => "gnome-session-manager",
                    SourceId::PowerDevil => "powerdevil",
                    SourceId::KWin => "kwin",
                    SourceId::Wayland => "wayland",
                    SourceId::Gamepad => "gamepad",
                };
                (
                    id,
                    Participant {
                        handles,
                        state: InhibitionState::new(name),
                        pulls: PullSeries::default(),
                        last_reading: None,
                        continuous: false,
                    },
                )
            })
            .collect();
        Self {
            preference: evaluate_inhibition_preference(config),
            release_delay,
            sources,
            legacy: None,
            pending: None,
            retry_at: None,
            diagnostics: None,
            completed_diagnostics: None,
        }
    }

    /// Keep the current monitor on its blocking adapters until runner integration.
    pub fn new(
        config: &Config,
        release_delay: Duration,
        push: Vec<Arc<dyn PushInhibitionAdapter>>,
        mut pull: Vec<Box<dyn PullInhibitionAdapter>>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers: Vec<_> = push
            .iter()
            .map(|adapter| {
                let adapter = Arc::clone(adapter);
                let stop = Arc::clone(&stop);
                thread::spawn(move || adapter.run(&stop))
            })
            .collect();
        // One worker retains the adapters' diagnostic history; each attempt has
        // its own reply channel. Cancelled replies cannot answer a later attempt.
        // The bounded queue also limits work if input repeatedly cancels checks.
        let (requests, receiver) = mpsc::sync_channel::<WorkerRequest>(1);
        let worker_stop = Arc::clone(&stop);
        workers.push(thread::spawn(move || {
            while let Ok(request) = receiver.recv() {
                if worker_stop.load(Ordering::SeqCst) {
                    break;
                }
                let mut adapters: Vec<&mut dyn PullInhibitionAdapter> = pull
                    .iter_mut()
                    .map(|adapter| adapter.as_mut() as &mut dyn PullInhibitionAdapter)
                    .collect();
                let result = evaluate_pull_inhibition(&mut adapters, &request.cancelled);
                let _ = request.reply.send(result);
            }
        }));
        let mut gate = Self::from_capabilities(config, release_delay, []);
        gate.legacy = Some(Workers {
            push,
            requests: Some(requests),
            stop,
            workers,
        });
        gate
    }

    /// Keep a single source's original observations for replay after a queue
    /// overflow. The first reading joins the preceding history. The first
    /// change cancels a pending check even if the source then changes back.
    pub(crate) fn retain_push_history(updates: &[AdapterUpdate], keep: &mut [bool]) {
        use InhibitionStatus::{Clear, Inhibited};
        let mut first_change = None;
        let mut last = None;
        let mut measured = None;
        let mut release = None;
        for (i, update) in updates.iter().enumerate() {
            let Some(status) = &update.inhibition else {
                continue;
            };
            match last {
                None => keep[i] = true,
                Some((_, previous)) if previous != status => {
                    first_change.get_or_insert(i);
                    if previous == &Inhibited && status == &Clear {
                        release = Some(i);
                    }
                }
                _ => {}
            }
            if matches!(status, Clear | Inhibited) {
                measured = Some(i);
            }
            last = Some((i, status));
        }
        // The latest reading, release and final status determine diagnostics.
        for i in [first_change, last.map(|(i, _)| i), measured, release]
            .into_iter()
            .flatten()
        {
            keep[i] = true;
        }
        // A retained Clear (including one in a combined observation) needs
        // the start of its clear run and its actual predecessor. Otherwise
        // dropping owner loss can turn recovery into a release.
        let mut previous = None;
        let mut start = None;
        for (i, update) in updates.iter().enumerate() {
            match update.inhibition {
                Some(Clear) => {
                    let beginning = *start.get_or_insert(i);
                    if keep[i] {
                        keep[beginning] = true;
                        if let Some(j) = previous {
                            keep[j] = true;
                        }
                    }
                }
                Some(_) => {
                    previous = Some(i);
                    start = None;
                }
                None => {}
            }
        }
    }

    /// Apply observations even while the preference bypasses the final gate.
    pub fn apply(&mut self, update: &AdapterUpdate) {
        let Some(source) = self.sources.get_mut(&update.source) else {
            return;
        };
        if update.pull.is_some() {
            source.pulls.record_delivery();
        }
        let Some(status) = &update.inhibition else {
            return;
        };
        let previous = (source.handles.push.is_some() && self.pending.is_some())
            .then(|| source.state.diagnostics.status.clone());
        // Only the first reading in a pull can follow an interrupted request.
        let continuous = match update.pull {
            Some(pull) => source.last_reading.replace(pull.id) == Some(pull.id) || pull.continuous,
            None => true,
        };
        match status {
            InhibitionStatus::Inhibited | InhibitionStatus::Clear => source.state.observe_reading(
                *status == InhibitionStatus::Inhibited,
                update.observed_at,
                continuous,
            ),
            InhibitionStatus::Absent => source.state.absent(),
            InhibitionStatus::Unavailable(reason) => source.state.unavailable(reason),
        }
        // Compare the stored statuses so both reasons use the same diagnostic bound.
        if previous.is_some_and(|old| old != source.state.diagnostics.status) {
            self.cancel();
        }
    }

    /// Raw maintained push evidence, independent of the honoring preference.
    pub fn maintained(&self) -> InhibitionSectionEvaluation {
        if let Some(workers) = &self.legacy {
            return InhibitionSectionEvaluation::from_readings(
                workers.push.iter().map(|a| a.evaluate()),
            );
        }
        InhibitionSectionEvaluation::from_readings(
            self.sources
                .values()
                .filter(|source| source.handles.push.is_some())
                .map(|source| source.state.evaluate()),
        )
    }

    /// The engine can read this locally. Pull checks and release timing belong
    /// to the final automatic blanking decision.
    pub fn blocks_blanking(&self) -> bool {
        !self.preference.bypass_inhibition && !self.maintained().allowed
    }

    /// Settings currently restart the service. This also makes an in-process
    /// preference/timeout change safe: discard old work before using new policy.
    pub fn configure(&mut self, config: &Config, release_delay: Duration) {
        let preference = evaluate_inhibition_preference(config);
        if self.preference != preference || self.release_delay != release_delay {
            self.cancel();
            self.preference = preference;
            self.release_delay = release_delay;
        }
    }

    pub fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancel(&mut self.sources);
        }
        self.retry_at = None;
        self.diagnostics = None;
        self.completed_diagnostics = None;
    }

    pub fn diagnostics(&self) -> Option<&BlankingEvaluation> {
        self.diagnostics.as_ref()
    }

    pub fn preference_diagnostics(&self) -> InhibitionPreferenceEvaluation {
        self.preference
    }

    /// Historical evidence for this idle attempt, never an input to the gate.
    pub(crate) fn completed_diagnostics(&self) -> Option<&BlankingEvaluation> {
        self.completed_diagnostics.as_ref()
    }

    pub(crate) fn pull_retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    pub fn can_blank(&mut self, now: Instant) -> bool {
        if self.preference.bypass_inhibition {
            self.cancel();
            return self.record(None, None, now, false);
        }
        let push = self.maintained();
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.worker_push_changed(&push))
        {
            self.cancel();
        }
        if let Some(pending) = &mut self.pending {
            match pending.try_finish(&mut self.sources) {
                Ok(pull) => {
                    let pending = self.pending.take().unwrap();
                    if pull.is_none() {
                        pending.cancel(&mut self.sources);
                    }
                    self.retry_at = Some(now + Self::RETRY_INTERVAL);
                    return self.record(Some(push), pull, now, false);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    return self.record(Some(push), None, now, true);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.cancel();
                    self.retry_at = Some(now + Self::RETRY_INTERVAL);
                }
            }
        }
        if self.retry_at.is_none_or(|deadline| now >= deadline) {
            if let Some(pull) = self.start_check(&push) {
                return self.record(Some(push), Some(pull), now, false);
            }
            self.retry_at = Some(now + Self::RETRY_INTERVAL);
        }
        self.record(Some(push), None, now, self.pending.is_some())
    }

    /// Only an empty set of available pull handles can finish immediately.
    fn start_check(
        &mut self,
        push: &InhibitionSectionEvaluation,
    ) -> Option<InhibitionSectionEvaluation> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let replies = if let Some(workers) = &self.legacy {
            let (reply, receiver) = mpsc::channel();
            let request = WorkerRequest {
                cancelled: Arc::clone(&cancelled),
                reply,
            };
            workers.requests.as_ref().unwrap().try_send(request).ok()?;
            Replies::Worker {
                reply: receiver,
                push: push.clone(),
            }
        } else {
            let mut measurements = BTreeMap::new();
            for (&id, source) in &mut self.sources {
                let Some(pull) = &source.handles.pull else {
                    continue;
                };
                if !pull.is_available() {
                    source.continuous = false;
                    continue;
                }
                let (pull_id, request, reply) = source
                    .pulls
                    .request(Arc::clone(&cancelled), source.continuous);
                measurements.insert(
                    id,
                    Measurement {
                        id: pull_id,
                        reply,
                        outcome: None,
                    },
                );
                pull.query(request);
            }
            if measurements.is_empty() {
                if let Some(section) = pull_section(&self.sources, &measurements) {
                    return Some(section);
                }
            }
            Replies::Sources(measurements)
        };
        self.pending = Some(PendingCheck { cancelled, replies });
        None
    }

    fn record(
        &mut self,
        push: Option<InhibitionSectionEvaluation>,
        pull: Option<InhibitionSectionEvaluation>,
        now: Instant,
        checking: bool,
    ) -> bool {
        let evaluation = reconcile(
            self.preference,
            push,
            pull,
            self.release_delay,
            now,
            checking,
        );
        let allowed = evaluation.can_blank;
        if evaluation.pull.is_some() || evaluation.preference.bypass_inhibition {
            self.completed_diagnostics = Some(evaluation.clone());
        }
        self.diagnostics = Some(evaluation);
        allowed
    }
}

impl Drop for Inhibition {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Per-source evidence. Source loss drops its inhibition contribution without
/// inventing an observed release.
pub(crate) struct InhibitionState {
    diagnostics: InhibitionDiagnostics,
}

impl InhibitionState {
    pub(crate) fn new(source: &'static str) -> Self {
        Self {
            diagnostics: InhibitionDiagnostics {
                source,
                status: InhibitionStatus::Unavailable("monitoring has not started".into()),
                observed_at: None,
                last_release_at: None,
            },
        }
    }

    pub(crate) fn unavailable(&mut self, reason: impl std::fmt::Display) {
        self.diagnostics.status =
            InhibitionStatus::Unavailable(reason.to_string().chars().take(512).collect());
    }

    pub(crate) fn absent(&mut self) {
        self.diagnostics.status = InhibitionStatus::Absent;
    }

    pub(crate) fn observe(&mut self, inhibited: bool, at: Instant) {
        self.observe_reading(inhibited, at, true);
    }

    fn observe_reading(&mut self, inhibited: bool, at: Instant, continuous: bool) {
        if continuous && !inhibited && self.diagnostics.status == InhibitionStatus::Inhibited {
            self.diagnostics.last_release_at = Some(at);
        }
        self.diagnostics.observed_at = Some(at);
        self.diagnostics.status = if inhibited {
            InhibitionStatus::Inhibited
        } else {
            InhibitionStatus::Clear
        };
    }

    pub(crate) fn evaluate(&self) -> InhibitionEvaluation {
        InhibitionEvaluation {
            allowed: self.diagnostics.status != InhibitionStatus::Inhibited,
            diagnostics: self.diagnostics.clone(),
        }
    }
}

#[cfg(test)]
mod facade_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse_config, ScreenBackend, ScreenIdleBlankPolicy};
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn preference_uses_the_runtime_config_default_and_effective_value() {
        for (setting, honoring, bypass) in [
            ("", ScreenHonorIdleInhibitorsPolicy::Disabled, true),
            (
                "screen_honor_idle_inhibitors=enabled",
                ScreenHonorIdleInhibitorsPolicy::Enabled,
                false,
            ),
            (
                "screen_honor_idle_inhibitors=disabled",
                ScreenHonorIdleInhibitorsPolicy::Disabled,
                true,
            ),
            // Keep the runtime loader's existing invalid-value fallback. The
            // settings editor still rejects invalid new writes independently.
            (
                "screen_honor_idle_inhibitors=invalid",
                ScreenHonorIdleInhibitorsPolicy::Disabled,
                true,
            ),
        ] {
            let config = parse_config(&format!(
                "tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\n{setting}\n"
            ))
            .unwrap();
            let result = evaluate_inhibition_preference(&config);
            assert_eq!(result.bypass_inhibition, bypass);
            assert_eq!(result.diagnostics.honoring, honoring);
        }
    }

    #[test]
    fn preference_has_no_desktop_or_activity_policy_gate() {
        let mut config =
            parse_config("tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\n").unwrap();
        for backend in [
            ScreenBackend::Auto,
            ScreenBackend::Gnome,
            ScreenBackend::Wayland,
        ] {
            config.screen_backend = backend;
            for idle_blank in [
                ScreenIdleBlankPolicy::Enabled,
                ScreenIdleBlankPolicy::Disabled,
            ] {
                config.screen_idle_blank = idle_blank;
                for (honoring, bypass) in [
                    (ScreenHonorIdleInhibitorsPolicy::Disabled, true),
                    (ScreenHonorIdleInhibitorsPolicy::Enabled, false),
                ] {
                    config.screen_honor_idle_inhibitors = honoring;
                    let result = evaluate_inhibition_preference(&config);
                    assert_eq!(result.bypass_inhibition, bypass);
                    assert_eq!(result.diagnostics.honoring, honoring);
                }
            }
        }
    }

    struct FakeAdapter(Mutex<InhibitionState>);

    impl FakeAdapter {
        fn new(name: &'static str) -> Self {
            Self(Mutex::new(InhibitionState::new(name)))
        }
    }

    impl PushInhibitionAdapter for FakeAdapter {
        fn run(&self, _: &AtomicBool) {
            // The fake publishes directly into its maintained state.
        }

        fn evaluate(&self) -> InhibitionEvaluation {
            self.0.lock().unwrap().evaluate()
        }
    }

    fn enabled_config() -> Config {
        parse_config("tv_ip=192.168.1.42\ntv_mac=aa:bb:cc:dd:ee:ff\ninput=HDMI_1\nscreen_honor_idle_inhibitors=enabled\n").unwrap()
    }

    fn section(state: &InhibitionState) -> InhibitionSectionEvaluation {
        let result = state.evaluate();
        InhibitionSectionEvaluation {
            allowed: result.allowed,
            contributions: vec![result],
        }
    }

    #[test]
    fn reconciliation_combines_sources_and_only_observed_releases_delay_blanking() {
        let config = enabled_config();
        let preference = evaluate_inhibition_preference(&config);
        let start = Instant::now();
        let delay = Duration::from_secs(10);
        let mut push = InhibitionState::new("push");
        let mut pull = InhibitionState::new("pull");
        let evaluate = |push: &InhibitionState, pull: &InhibitionState, now| {
            reconcile(
                preference,
                Some(section(push)),
                Some(section(pull)),
                delay,
                now,
                false,
            )
        };
        assert!(
            evaluate(&push, &pull, start).can_blank,
            "no observed inhibitors"
        );
        for push_inhibited in [false, true] {
            for pull_inhibited in [false, true] {
                push.observe(push_inhibited, start);
                pull.observe(pull_inhibited, start);
                assert_eq!(
                    evaluate(&push, &pull, start + delay).can_blank,
                    !push_inhibited && !pull_inhibited
                );
            }
        }
        push.observe(true, start);
        pull.observe(true, start);
        push.observe(false, start + Duration::from_secs(1));
        assert!(
            !evaluate(&push, &pull, start + delay * 2).can_blank,
            "overlapping inhibitor still active"
        );
        pull.observe(false, start + Duration::from_secs(4));
        let deadline = start + Duration::from_secs(14);
        let denied = evaluate(&push, &pull, deadline - Duration::from_nanos(1));
        assert!(!denied.can_blank);
        assert_eq!(denied.release_not_before, Some(deadline));
        // Repeated clear replies and a delayed completion do not restart delay.
        pull.observe(false, start + Duration::from_secs(12));
        assert!(evaluate(&push, &pull, deadline).can_blank);
        assert!(evaluate(&push, &pull, deadline + delay).can_blank);
        // Failure drops known inhibition; clear recovery is not a release.
        push.observe(true, deadline);
        push.unavailable("query failed");
        pull.absent();
        assert!(evaluate(&push, &pull, deadline).can_blank);
        push.observe(false, deadline);
        assert!(evaluate(&push, &pull, deadline).can_blank);
    }

    struct ControlledPull {
        calls: mpsc::Sender<Arc<AtomicBool>>,
        replies: mpsc::Receiver<InhibitionEvaluation>,
    }

    impl PullInhibitionAdapter for ControlledPull {
        fn query(&mut self, cancelled: &AtomicBool) -> Option<InhibitionEvaluation> {
            // Deliberately complete even after cancellation. The section and
            // facade must discard this reply independently of adapter goodwill.
            let seen_cancel = Arc::new(AtomicBool::new(false));
            self.calls.send(Arc::clone(&seen_cancel)).unwrap();
            let reply = self.replies.recv_timeout(Duration::from_secs(2)).unwrap();
            seen_cancel.store(cancelled.load(Ordering::SeqCst), Ordering::SeqCst);
            Some(reply)
        }
    }

    fn finish_check(gate: &mut Inhibition, now: Instant) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let allowed = gate.can_blank(now);
            if !gate.diagnostics().unwrap().checking {
                return allowed;
            }
            assert!(Instant::now() < deadline, "worker completion timed out");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn gate_discards_cancelled_answers_bounds_retries_and_never_reuses_permission() {
        let (calls, called) = mpsc::channel();
        let (reply, replies) = mpsc::channel();
        let config = enabled_config();
        let mut gate = Inhibition::new(
            &config,
            Duration::from_secs(5),
            vec![],
            vec![Box::new(ControlledPull { calls, replies })],
        );
        let now = Instant::now();
        let mut source = InhibitionState::new("pull");
        source.observe(false, now);
        assert!(!gate.can_blank(now));
        let cancelled = called.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!gate.can_blank(now)); // nonblocking while adapter waits
        assert!(gate.diagnostics().unwrap().checking);
        gate.cancel(); // activity or lifecycle invalidates the attempt
        reply.send(source.evaluate()).unwrap();
        assert!(!gate.can_blank(now));
        let _ = called.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(cancelled.load(Ordering::SeqCst));
        source.observe(true, now);
        reply.send(source.evaluate()).unwrap();
        assert!(!finish_check(&mut gate, now));
        let completed = gate.completed_diagnostics().unwrap().clone();
        for _ in 0..100 {
            assert!(!gate.can_blank(now + Duration::from_millis(999)));
        }
        assert!(gate.diagnostics().unwrap().pull.is_none());
        assert_eq!(gate.completed_diagnostics(), Some(&completed));
        assert!(called.try_recv().is_err(), "no busy query retry");
        let next = now + Duration::from_secs(1);
        assert!(!gate.can_blank(next));
        let _ = called.recv_timeout(Duration::from_secs(1)).unwrap();
        // An absent source is neutral and does not manufacture a release.
        source.absent();
        reply.send(source.evaluate()).unwrap();
        assert!(finish_check(&mut gate, next));
        assert!(
            !gate.can_blank(next),
            "permission was consumed by its attempt"
        );
        assert!(gate.completed_diagnostics().unwrap().can_blank);
        assert!(!gate.diagnostics().unwrap().can_blank);
        gate.cancel();
        assert!(gate.completed_diagnostics().is_none());
        assert!(gate.diagnostics().is_none());
    }

    #[test]
    fn preference_and_push_changes_invalidate_in_flight_checks() {
        let (calls, called) = mpsc::channel();
        let (reply, replies) = mpsc::channel();
        let mut config = enabled_config();
        let push = Arc::new(FakeAdapter::new("push"));
        let now = Instant::now();
        push.0.lock().unwrap().observe(false, now);
        let mut gate = Inhibition::new(
            &config,
            Duration::from_secs(5),
            vec![push.clone()],
            vec![Box::new(ControlledPull { calls, replies })],
        );
        let mut pull = InhibitionState::new("pull");
        pull.observe(false, now);
        assert!(!gate.can_blank(now));
        let cancelled = called.recv_timeout(Duration::from_secs(1)).unwrap();
        push.0.lock().unwrap().observe(true, now);
        assert!(!gate.can_blank(now));
        reply.send(pull.evaluate()).unwrap();
        let cancelled_by_config = called.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(cancelled.load(Ordering::SeqCst));
        config.screen_honor_idle_inhibitors = ScreenHonorIdleInhibitorsPolicy::Disabled;
        gate.configure(&config, Duration::from_secs(5));
        assert!(
            gate.can_blank(now),
            "disabled honoring bypasses pending work"
        );
        assert!(gate.diagnostics().unwrap().push.is_none());
        reply.send(pull.evaluate()).unwrap();
        config.screen_honor_idle_inhibitors = ScreenHonorIdleInhibitorsPolicy::Enabled;
        gate.configure(&config, Duration::from_secs(5));
        assert!(!gate.can_blank(now));
        let _ = called.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(cancelled_by_config.load(Ordering::SeqCst));
        reply.send(pull.evaluate()).unwrap();
        assert!(!finish_check(&mut gate, now), "push inhibitor still blocks");

        push.0.lock().unwrap().observe(false, now);
        // A timeout edit changes release delay, without inventing a release.
        gate.configure(&config, Duration::ZERO);
        assert!(!gate.can_blank(now));
        let _ = called.recv_timeout(Duration::from_secs(1)).unwrap();
        reply.send(pull.evaluate()).unwrap();
        assert!(finish_check(&mut gate, now));
    }

    #[test]
    fn only_observed_inhibition_denies_permission() {
        let mut state = InhibitionState::new("test");
        assert!(state.evaluate().allowed);
        state.absent();
        assert!(state.evaluate().allowed);
        assert_eq!(
            state.evaluate().diagnostics.status,
            InhibitionStatus::Absent
        );
        for inhibited in [true, false] {
            state.observe(inhibited, Instant::now());
            let result = state.evaluate();
            assert_eq!(result.allowed, !inhibited);
            assert_eq!(
                result.diagnostics.status == InhibitionStatus::Inhibited,
                inhibited
            );
        }
        state.observe(true, Instant::now());
        assert!(!state.evaluate().allowed);
        state.unavailable("connection lost");
        assert!(state.evaluate().allowed);
        state.observe(true, Instant::now());
        state.absent();
        assert!(state.evaluate().allowed);
    }

    #[test]
    fn release_history_records_only_observed_transitions() {
        let now = Instant::now();
        let mut state = InhibitionState::new("test");
        state.observe(false, now);
        state.observe(false, now + Duration::from_secs(1));
        assert_eq!(state.evaluate().diagnostics.last_release_at, None);
        state.observe(true, now + Duration::from_secs(2));
        state.observe(true, now + Duration::from_secs(3));
        assert_eq!(state.evaluate().diagnostics.last_release_at, None);
        let released = now + Duration::from_secs(4);
        state.observe(false, released);
        let quiet = state.evaluate();
        assert_eq!(quiet, state.evaluate());
        state.observe(false, now + Duration::from_secs(5));
        assert_eq!(state.evaluate().diagnostics.last_release_at, Some(released));
        state.observe(true, now + Duration::from_secs(6));
        state.unavailable("connection lost");
        assert!(state.evaluate().allowed);
        state.observe(false, now + Duration::from_secs(7));
        assert_eq!(state.evaluate().diagnostics.last_release_at, Some(released));
    }

    #[test]
    fn section_combines_independent_sources_without_losing_other_denials() {
        let first = FakeAdapter::new("first");
        let second = FakeAdapter::new("second");
        for first_inhibited in [false, true] {
            for second_inhibited in [false, true] {
                first
                    .0
                    .lock()
                    .unwrap()
                    .observe(first_inhibited, Instant::now());
                second
                    .0
                    .lock()
                    .unwrap()
                    .observe(second_inhibited, Instant::now());
                let result = evaluate_push_inhibition(&[&first, &second]);
                assert_eq!(result.allowed, !first_inhibited && !second_inhibited);
                assert_eq!(result.contributions, [first.evaluate(), second.evaluate()]);
            }
        }
        first.0.lock().unwrap().absent();
        assert!(!evaluate_push_inhibition(&[&first, &second]).allowed);
        second.0.lock().unwrap().unavailable("refresh failed");
        assert!(evaluate_push_inhibition(&[&first, &second]).allowed);
        first.0.lock().unwrap().observe(true, Instant::now());
        assert!(!evaluate_push_inhibition(&[&first, &second]).allowed);
        first.0.lock().unwrap().observe(false, Instant::now());
        second.0.lock().unwrap().observe(false, Instant::now());
        assert!(evaluate_push_inhibition(&[&first, &second]).allowed);
        assert!(evaluate_push_inhibition(&[]).allowed);
    }

    #[test]
    fn failure_diagnostics_are_bounded() {
        let mut state = InhibitionState::new("test");
        state.unavailable("é".repeat(1000));
        let InhibitionStatus::Unavailable(reason) = state.evaluate().diagnostics.status else {
            panic!("expected unavailable");
        };
        assert_eq!(reason.chars().count(), 512);
    }

    struct FakePull {
        state: InhibitionState,
        queries: usize,
        cancel: bool,
    }

    impl FakePull {
        fn new(source: &'static str) -> Self {
            Self {
                state: InhibitionState::new(source),
                queries: 0,
                cancel: false,
            }
        }
    }

    impl PullInhibitionAdapter for FakePull {
        fn query(&mut self, cancelled: &AtomicBool) -> Option<InhibitionEvaluation> {
            self.queries += 1;
            if self.cancel {
                cancelled.store(true, Ordering::SeqCst);
            }
            Some(self.state.evaluate())
        }
    }

    #[test]
    fn pull_section_queries_every_source_on_every_attempt_with_matching_diagnostics() {
        let cancelled = AtomicBool::new(false);
        let mut first = FakePull::new("first");
        let mut second = FakePull::new("second");
        for (index, (a, b)) in [(false, false), (true, false), (true, true), (false, true)]
            .into_iter()
            .enumerate()
        {
            first.state.observe(a, Instant::now());
            second.state.observe(b, Instant::now());
            let result =
                evaluate_pull_inhibition(&mut [&mut first, &mut second], &cancelled).unwrap();
            assert_eq!(result.allowed, !a && !b);
            assert_eq!(
                result.contributions,
                [first.state.evaluate(), second.state.evaluate()]
            );
            assert_eq!((first.queries, second.queries), (index + 1, index + 1));
        }
        first.state.absent();
        assert!(
            !evaluate_pull_inhibition(&mut [&mut first, &mut second], &cancelled)
                .unwrap()
                .allowed
        );
        second.state.unavailable("failed current check");
        let result = evaluate_pull_inhibition(&mut [&mut first, &mut second], &cancelled).unwrap();
        assert!(result.allowed);
        assert_eq!(
            result.contributions,
            [first.state.evaluate(), second.state.evaluate()]
        );
        assert!(
            evaluate_pull_inhibition(&mut [], &cancelled)
                .unwrap()
                .allowed
        );
    }

    #[test]
    fn cancelled_pull_sections_have_no_verdict_or_further_queries() {
        let cancelled = AtomicBool::new(true);
        let mut first = FakePull::new("first");
        let mut second = FakePull::new("second");
        assert!(evaluate_pull_inhibition(&mut [&mut first], &cancelled).is_none());
        assert!(evaluate_pull_inhibition(&mut [], &cancelled).is_none());
        assert_eq!(first.queries, 0);

        cancelled.store(false, Ordering::SeqCst);
        first.cancel = true;
        assert!(evaluate_pull_inhibition(&mut [&mut first, &mut second], &cancelled).is_none());
        assert_eq!((first.queries, second.queries), (1, 0));

        cancelled.store(false, Ordering::SeqCst);
        // Even cancellation during the last adapter discards the whole verdict.
        assert!(evaluate_pull_inhibition(&mut [&mut first], &cancelled).is_none());
    }
}
