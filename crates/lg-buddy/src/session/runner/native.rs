use super::*;
use crate::inhibition::InhibitionCapabilities;
use crate::session::activity::{
    Activity, ActivityCapabilities, ActivityObservation, WakeObservation,
};
use crate::session::inactivity::ActivityRequests;
use crate::sources::desktop::{PullRequest, UpdateSink};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};

pub(super) const QUEUE_SIZE: usize = 64;
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Adjacent wakes share a batch. When the FIFO fills, the same reserved
/// space accepts GNOME push changes so the worker can still rearm Mutter.
pub(super) struct DesktopBatch(Vec<AdapterUpdate>);

impl DesktopBatch {
    fn push(&mut self, update: AdapterUpdate) {
        if ActivityContributions::can_coalesce(&update) {
            // A state change ends a wake burst. Never move a later input
            // ahead of a snapshot or overwrite an earlier combined update.
            if let Some(previous) = self
                .0
                .iter_mut()
                .rev()
                .take_while(|old| ActivityContributions::can_coalesce(old))
                .find(|old| old.source == update.source && old.wake == update.wake)
            {
                previous.observed_at = previous.observed_at.max(update.observed_at);
                return;
            }
        }
        if self.0.len() == QUEUE_SIZE {
            self.compact();
        }
        self.0.push(update);
    }

    fn compact(&mut self) {
        // Only GNOME pushes and standalone desktop wakes can share this
        // tail. Retain whole observations, in arrival order, across bursts.
        let mut keep = [false; QUEUE_SIZE];

        // The first wake can trigger a restore. Keep its whole burst so take()
        // sorts the same events, and keep the change that ends it so later
        // wakes cannot merge into it, even across repeated compactions.
        for (i, update) in self
            .0
            .iter()
            .enumerate()
            .skip_while(|(_, u)| u.wake.is_none())
        {
            keep[i] = true;
            if !ActivityContributions::can_coalesce(update) {
                break;
            }
        }

        // At most six standalone wakes above, plus six latest wake keys,
        // one boundary, two availability states and five inhibition entries.
        // Even with two predecessors per retained Clear, this needs <= 48 slots.
        let mut wakes = BTreeMap::new();
        let mut availability = [None; 2];
        for (i, update) in self.0.iter().enumerate() {
            if let Some(kind) = update.wake {
                let latest = wakes.entry((update.source, kind)).or_insert(i);
                if update.observed_at >= self.0[*latest].observed_at {
                    *latest = i;
                }
            }
            if let Some(status) = &update.activity {
                let available = matches!(status, ActivityObservation::Available { .. });
                availability[available as usize] = Some(i);
            }
        }
        for i in wakes
            .into_values()
            .chain(availability.into_iter().flatten())
        {
            keep[i] = true;
        }
        Inhibition::retain_push_history(&self.0, &mut keep);
        let mut retain = keep.into_iter();
        self.0.retain(|_| retain.next().unwrap());
        debug_assert!(self.0.len() < QUEUE_SIZE);
    }

    pub(super) fn take(mut self) -> Vec<AdapterUpdate> {
        for wakes in self
            .0
            .split_mut(|update| !ActivityContributions::can_coalesce(update))
        {
            wakes.sort_by_key(|update| (update.observed_at, update.source, update.wake));
        }
        self.0
    }
}

/// One FIFO with QUEUE_SIZE ordinary slots and a bounded desktop tail.
struct RunnerQueue {
    messages: Mutex<Option<VecDeque<RunnerMessage>>>,
    ready: Condvar,
    space: Condvar,
    #[cfg(test)]
    waiting_for_space: std::sync::OnceLock<mpsc::Sender<()>>,
}

#[derive(Clone)]
pub(super) struct RunnerSender(Arc<RunnerQueue>);
pub(super) struct RunnerReceiver(Arc<RunnerQueue>);

impl RunnerSender {
    pub(super) fn channel() -> (Self, RunnerReceiver) {
        let queue = Arc::new(RunnerQueue {
            messages: Mutex::new(Some(VecDeque::with_capacity(QUEUE_SIZE + 1))),
            ready: Condvar::new(),
            space: Condvar::new(),
            #[cfg(test)]
            waiting_for_space: Default::default(),
        });
        (Self(queue.clone()), RunnerReceiver(queue))
    }

    #[cfg(test)]
    pub(super) fn observe_space_wait(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        self.0.waiting_for_space.set(tx).unwrap();
        rx
    }

    fn full(&self, queue: &VecDeque<RunnerMessage>) -> bool {
        let full = queue.len() >= QUEUE_SIZE;
        #[cfg(test)]
        if full {
            if let Some(waiting) = self.0.waiting_for_space.get() {
                let _ = waiting.send(());
            }
        }
        full
    }

    fn lock_queue(&self, allow_full: bool) -> MutexGuard<'_, Option<VecDeque<RunnerMessage>>> {
        let mut state = self.0.messages.lock().expect("runner queue");
        if !allow_full {
            state = self
                .0
                .space
                .wait_while(state, |queue| {
                    queue.as_ref().is_some_and(|messages| self.full(messages))
                })
                .expect("runner queue");
        }
        state
    }

    pub(super) fn send(
        &self,
        message: RunnerMessage,
    ) -> Result<(), mpsc::SendError<RunnerMessage>> {
        let (wake, gnome_push) = match &message {
            RunnerMessage::Update(update) => (
                ActivityContributions::can_coalesce(update),
                update.source == SourceId::Gnome && update.pull.is_none(),
            ),
            _ => (false, false),
        };
        let mut state = self.lock_queue(wake || gnome_push);
        let Some(queue) = state.as_mut() else {
            return Err(mpsc::SendError(message));
        };
        match message {
            RunnerMessage::Update(update) if wake || (gnome_push && queue.len() >= QUEUE_SIZE) => {
                if let Some(RunnerMessage::DesktopBatch(batch)) = queue.back_mut() {
                    batch.push(update);
                    return Ok(());
                }
                queue.push_back(RunnerMessage::DesktopBatch(DesktopBatch(vec![update])));
            }
            other => queue.push_back(other),
        }
        self.0.ready.notify_one();
        Ok(())
    }
}

impl RunnerReceiver {
    fn recv_timeout(&self, timeout: Duration) -> Option<RunnerMessage> {
        let mut state = self.0.messages.lock().expect("runner queue");
        if !timeout.is_zero() {
            (state, _) = self
                .0
                .ready
                .wait_timeout_while(state, timeout, |queue| {
                    queue.as_ref().is_some_and(VecDeque::is_empty)
                })
                .expect("runner queue");
        }
        let queue = state.as_mut()?;
        let message = queue.pop_front()?;
        if queue.len() < QUEUE_SIZE {
            self.0.space.notify_one();
        }
        Some(message)
    }

    pub(super) fn try_recv(&self) -> Option<RunnerMessage> {
        self.recv_timeout(Duration::ZERO)
    }
}

impl Drop for RunnerReceiver {
    fn drop(&mut self) {
        // Disconnect before joining workers, including senders waiting for space.
        *self.0.messages.lock().expect("runner queue") = None;
        self.0.space.notify_all();
    }
}

impl UpdateSink for RunnerSender {
    fn send(&self, update: AdapterUpdate) -> Result<(), mpsc::SendError<AdapterUpdate>> {
        self.send(RunnerMessage::Update(update)).map_err(|error| {
            let RunnerMessage::Update(update) = error.0 else {
                unreachable!()
            };
            mpsc::SendError(update)
        })
    }

    fn send_pull(
        &self,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<(), mpsc::SendError<AdapterUpdate>> {
        let mut state = self.lock_queue(false);
        let Some(queue) = state.as_mut() else {
            return Err(mpsc::SendError(update));
        };
        self.insert_pull(queue, request, update).map(|_| ())
    }

    fn try_send_pull(
        &self,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<bool, mpsc::TrySendError<AdapterUpdate>> {
        let mut state = self.lock_queue(true);
        let Some(queue) = state.as_mut() else {
            return Err(mpsc::TrySendError::Disconnected(update));
        };
        if self.full(queue) {
            return Err(mpsc::TrySendError::Full(update));
        }
        self.insert_pull(queue, request, update)
            .map_err(|error| mpsc::TrySendError::Disconnected(error.0))
    }
}

impl RunnerSender {
    fn insert_pull(
        &self,
        queue: &mut VecDeque<RunnerMessage>,
        request: &PullRequest,
        update: AdapterUpdate,
    ) -> Result<bool, mpsc::SendError<AdapterUpdate>> {
        let accepted = request.commit(update, |update| {
            queue.push_back(RunnerMessage::Update(update));
            Ok(())
        })?;
        if accepted {
            self.0.ready.notify_one();
        } else {
            // Cancellation left the slot free for another waiting producer.
            self.0.space.notify_one();
        }
        Ok(accepted)
    }
}

struct Workers {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for worker in &self.handles {
            worker.thread().unpark();
        }
        for worker in self.handles.drain(..) {
            let _ = worker.join();
        }
    }
}

pub(super) struct NativeRunner {
    backend: ScreenBackend,
    pub(super) sender: RunnerSender,
    // Drop the receiver and cancel facade requests before joining producers.
    receiver: RunnerReceiver,
    pub(super) activity: Activity,
    pub(super) inhibition: Option<Inhibition>,
    pub(super) engine: InactivityEngine,
    requests: ActivityRequests,
    desktop: BTreeMap<SourceId, ActivityStatus>,
    contributions: ActivityContributions,
    _workers: Workers,
}

impl NativeRunner {
    #[cfg(test)]
    pub(super) fn start(
        backend: ScreenBackend,
        config: Option<&Config>,
        engine: InactivityEngine,
        sources: Vec<Box<dyn SourceAdapter>>,
    ) -> Self {
        Self::with_gamepad(
            backend,
            config,
            engine,
            sources,
            GamepadActivitySourceMode::Disabled,
        )
    }

    pub(super) fn with_gamepad(
        backend: ScreenBackend,
        config: Option<&Config>,
        mut engine: InactivityEngine,
        mut sources: Vec<Box<dyn SourceAdapter>>,
        mode: GamepadActivitySourceMode,
    ) -> Self {
        let (sender, receiver) = RunnerSender::channel();
        if mode != GamepadActivitySourceMode::Disabled {
            sources.push(Box::new(GamepadSource {
                mode,
                diagnostics: sender.clone(),
            }));
        }
        let mut desktop = BTreeMap::new();
        let mut activity = Activity::new(sources.iter().filter_map(|source| {
            let id = source.id();
            match id {
                SourceId::Gnome if backend == ScreenBackend::Wayland => return None,
                SourceId::Wayland if backend == ScreenBackend::Gnome => return None,
                SourceId::Gnome | SourceId::Wayland => {
                    desktop.insert(id, ActivityStatus::default());
                }
                _ => {}
            }
            Some((
                id,
                ActivityCapabilities {
                    push: source.push_activity(),
                    pull: source.pull_activity(),
                },
            ))
        }));
        activity.set_idle_interval(engine.activity_requests().idle_interval);
        engine.observe_evaluation(&activity.evaluate(Instant::now()));
        let requests = engine.activity_requests();
        Self::apply_requests(&mut activity, None, requests);
        let inhibition = config.map(|config| {
            Inhibition::from_capabilities(
                config,
                requests.idle_interval,
                sources.iter().map(|source| {
                    (
                        source.id(),
                        InhibitionCapabilities {
                            push: source.push_inhibition(),
                            pull: source.pull_inhibition(),
                        },
                    )
                }),
            )
        });
        let mut workers = Workers {
            stop: Arc::new(AtomicBool::new(false)),
            handles: Vec::new(),
        };
        let updates: UpdateSender = Arc::new(sender.clone());
        for source in sources {
            let updates = updates.clone();
            let stop = workers.stop.clone();
            workers
                .handles
                .push(thread::spawn(move || source.run(updates, &stop)));
        }
        Self {
            backend,
            sender,
            receiver,
            activity,
            inhibition,
            engine,
            requests,
            desktop,
            contributions: ActivityContributions::default(),
            _workers: workers,
        }
    }

    fn sync_requests(&mut self) {
        let next = self.engine.activity_requests();
        Self::apply_requests(&mut self.activity, Some(self.requests), next);
        self.requests = next;
    }

    fn apply_requests(
        activity: &mut Activity,
        previous: Option<ActivityRequests>,
        next: ActivityRequests,
    ) {
        if previous.is_some_and(|r| r.query_pending) != next.query_pending {
            if next.query_pending {
                activity.query();
            } else {
                activity.cancel_query();
            }
        }
        if previous.and_then(|r| r.watch_input_from) != next.watch_input_from {
            if let Some(at) = next.watch_input_from {
                activity.watch_next_input(at);
            } else {
                activity.cancel_input_watch();
            }
        }
    }

    fn cancel_gate(&mut self) {
        if let Some(gate) = &mut self.inhibition {
            gate.cancel();
        }
    }

    fn desktop_status_change(&self, update: &AdapterUpdate) -> Option<ActivityStatus> {
        let previous = self.desktop.get(&update.source)?;
        let status = match update.activity.as_ref()? {
            ActivityObservation::Available { .. } => ActivityStatus::Available,
            ActivityObservation::Unavailable(reason) => ActivityStatus::Unavailable(reason.clone()),
        };
        (previous != &status).then_some(status)
    }

    fn apply<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
        update: AdapterUpdate,
    ) -> Result<(), SessionRunnerError> {
        if !self.contributions.record(&update) {
            return Ok(());
        }
        // Readiness and the activity reading can change independently. A
        // source can first become ready with the initial Unknown reading.
        let status_change = self.desktop_status_change(&update);
        let reading = update
            .activity
            .as_ref()
            .zip(self.activity.reading(update.source));
        let changed = reading.is_some_and(|(new, previous)| new != previous);
        let evaluate = reading.is_some();
        let wake = self.activity.apply(&update);
        if let Some(gate) = &mut self.inhibition {
            gate.apply(&update);
        }
        if status_change.is_some() || changed || wake.is_some() {
            self.cancel_gate();
        }
        let activity = evaluate.then(|| self.activity.evaluate(update.observed_at));
        let inhibition = update
            .inhibition
            .as_ref()
            .and_then(|_| self.inhibition.as_ref().map(Inhibition::blocks_blanking));
        let wake = wake.map(wake_input);
        let pending = self.engine.timed_power_off_pending();
        let decision =
            self.engine
                .observe_update(activity, inhibition, wake.map(|(_, kind, at)| (kind, at)));
        self.sync_requests();
        if let Some((source, kind, _)) = wake {
            dispatch_wake(writer, dispatcher, source, kind, decision, pending)?;
        }
        if let Some(status) = status_change {
            let detail = match &status {
                ActivityStatus::Available => "ready",
                ActivityStatus::Unavailable(reason) => reason,
            };
            writeln!(
                writer,
                "LG Buddy Monitor: activity source={} available={} last_activity_age_ms={:?} detail={}",
                desktop_name(update.source),
                status.is_available(),
                self.contributions.latest_activity(update.source).map(|at|at.elapsed().as_millis()),
                detail
            )?;
            self.desktop.insert(update.source, status);
        }
        Ok(())
    }

    fn message<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
        message: RunnerMessage,
    ) -> Result<bool, SessionRunnerError> {
        match message {
            RunnerMessage::DesktopBatch(batch) => {
                for update in batch.take() {
                    self.apply(writer, dispatcher, update)?;
                }
            }
            RunnerMessage::Update(update) => self.apply(writer, dispatcher, update)?,
            RunnerMessage::SystemBlank {
                source,
                observed_at,
            } => {
                let decision = self.engine.observe_provider_idle(observed_at);
                if decision == InactivityDecision::BlankNow {
                    self.cancel_gate();
                }
                self.sync_requests();
                dispatch_system_blank(writer, dispatcher, &mut self.engine, source, decision)?;
            }
            RunnerMessage::EligibilityChanged => {
                self.cancel_gate();
                self.engine.cancel_activity_query();
                self.sync_requests();
            }
            RunnerMessage::Diagnostic(message) => writeln!(writer, "LG Buddy Monitor: {message}")?,
            RunnerMessage::ActivityObservation {
                source,
                observation,
                observed_at,
            } => {
                self.cancel_gate();
                handle_inactivity_observation(
                    writer,
                    dispatcher,
                    &mut self.engine,
                    source,
                    observation,
                    observed_at,
                )?;
                self.sync_requests();
            }
            RunnerMessage::SessionEvent {
                event,
                source,
                observed_at,
            } => {
                if event != SessionEvent::Idle {
                    self.cancel_gate();
                }
                match event {
                    SessionEvent::Idle => {}
                    SessionEvent::Lock => {
                        let decision = self.engine.observe_lock(observed_at);
                        self.sync_requests();
                        if decision == InactivityDecision::BlankNow {
                            handle_blank_request(
                                writer,
                                dispatcher,
                                &mut self.engine,
                                source,
                                event,
                            )?;
                        }
                    }
                    SessionEvent::Unlock
                    | SessionEvent::BeforeSleep
                    | SessionEvent::AfterResume => {
                        if event == SessionEvent::Unlock {
                            self.engine.observe_unlock();
                        } else {
                            self.engine.cancel_activity_query();
                        }
                        self.sync_requests();
                        dispatcher.dispatch_event_from_source(writer, source, event)?;
                    }
                    SessionEvent::Active
                    | SessionEvent::WakeRequested
                    | SessionEvent::UserActivity => {
                        let kind = match event {
                            SessionEvent::Active => InactivityObservation::ProviderActive,
                            SessionEvent::WakeRequested => InactivityObservation::WakeRequested,
                            _ => InactivityObservation::UserActivityObserved,
                        };
                        handle_inactivity_observation(
                            writer,
                            dispatcher,
                            &mut self.engine,
                            source,
                            kind,
                            observed_at,
                        )?;
                        self.sync_requests();
                    }
                }
            }
            #[cfg(test)]
            RunnerMessage::MonitorExited(result) => {
                result?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn drain<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
    ) -> Result<bool, SessionRunnerError> {
        // A wake can block on the TV. Recheck the channel on return before
        // completing a pull or acting on an expired deadline.
        while let Some(message) = self.receiver.try_recv() {
            if !self.message(writer, dispatcher, message)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn process_ready<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
        clock: impl Fn() -> Instant,
    ) -> Result<bool, SessionRunnerError> {
        if !self.drain(writer, dispatcher)? {
            return Ok(false);
        }
        if self.activity.take_query_result().is_some() {
            // Completion uses a separate reply channel. Drain again after
            // receiving it to include everything published before the reply.
            if !self.drain(writer, dispatcher)? {
                return Ok(false);
            }
            self.engine
                .complete_activity_query(clock(), |at| self.activity.evaluate(at));
            self.sync_requests();
        }
        let now = clock();
        let decision = self.engine.observe_deadline(
            now,
            || self.activity.evaluate(now),
            || {
                self.inhibition
                    .as_mut()
                    .is_none_or(|gate| gate.can_blank(now))
            },
        );
        self.sync_requests();
        dispatch_deadline(writer, dispatcher, &mut self.engine, decision)?;
        Ok(true)
    }

    pub(super) fn run<W: Write, E: SessionActionExecutor>(
        mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
        snapshot: &MonitorDiagnostics,
        started_at: Instant,
        test_timeout: Option<Duration>,
    ) -> Result<(), SessionRunnerError> {
        while !test_timeout_reached(started_at, test_timeout) {
            let activity = self
                .desktop
                .iter()
                .map(|(&source, status)| {
                    (
                        desktop_name(source),
                        status.clone(),
                        self.contributions.latest_activity(source),
                    )
                })
                .collect();
            snapshot.publish(
                self.backend,
                activity,
                self.inhibition.as_ref(),
                &self.engine,
            );
            if let Some(message) = self.receiver.recv_timeout(POLL_INTERVAL) {
                if !self.message(writer, dispatcher, message)? {
                    break;
                }
            }
            if !self.process_ready(writer, dispatcher, Instant::now)? {
                break;
            }
        }
        Ok(())
    }
}

fn desktop_name(id: SourceId) -> &'static str {
    match id {
        SourceId::Gnome => "gnome",
        SourceId::Wayland => "wayland",
        _ => unreachable!("desktop activity only"),
    }
}

fn wake_input(wake: WakeObservation) -> (EventSource, InactivityObservation, Instant) {
    let source = if wake.source == SourceId::Gamepad {
        EventSource::AuxiliaryInput
    } else {
        EventSource::DesktopSession
    };
    let kind = match wake.event {
        WakeEvent::IndependentInput if source == EventSource::AuxiliaryInput => {
            InactivityObservation::UserActivityObserved
        }
        WakeEvent::IndependentInput => InactivityObservation::DesktopActivityObserved,
        WakeEvent::ProviderActive => InactivityObservation::ProviderActive,
        WakeEvent::WakeRequested => InactivityObservation::WakeRequested,
    };
    (source, kind, wake.observed_at)
}
