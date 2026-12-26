use super::*;
use crate::inhibition::InhibitionCapabilities;
use crate::session::activity::{
    Activity, ActivityCapabilities, ActivityObservation, WakeObservation,
};
use crate::session::inactivity::ActivityRequests;
use crate::sources::desktop::UpdateSink;
use std::collections::BTreeMap;

const QUEUE_SIZE: usize = 64;
const POLL_INTERVAL: Duration = Duration::from_millis(50);

impl UpdateSink for RunnerSender {
    fn send(&self, update: AdapterUpdate) -> Result<(), mpsc::SendError<AdapterUpdate>> {
        self.send(RunnerMessage::Update(update)).map_err(|error| {
            let RunnerMessage::Update(update) = error.0 else {
                unreachable!()
            };
            mpsc::SendError(update)
        })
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
    receiver: mpsc::Receiver<RunnerMessage>,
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
        let (sender, receiver) = mpsc::sync_channel(QUEUE_SIZE);
        if mode != GamepadActivitySourceMode::Disabled {
            sources.push(Box::new(GamepadSource {
                mode,
                diagnostics: sender.clone(),
            }));
        }
        let mut desktop = BTreeMap::new();
        let activity = Activity::new(sources.iter().filter_map(|source| {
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
        let requests = engine.activity_requests();
        activity.set_idle_interval(requests.idle_interval);
        engine.observe_evaluation(&activity.evaluate(Instant::now()));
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
        if self.requests.query_pending != next.query_pending {
            if next.query_pending {
                self.activity.query();
            } else {
                self.activity.cancel_query();
            }
        }
        if self.requests.watch_input_from != next.watch_input_from {
            if let Some(at) = next.watch_input_from {
                self.activity.watch_next_input(at);
            } else {
                self.activity.cancel_input_watch();
            }
        }
        self.requests = next;
    }

    fn cancel_gate(&mut self) {
        if let Some(gate) = &mut self.inhibition {
            gate.cancel();
        }
    }

    fn apply<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
        update: AdapterUpdate,
    ) -> Result<(), SessionRunnerError> {
        let wake = self.activity.apply(&update);
        if let Some(gate) = &mut self.inhibition {
            gate.apply(&update);
        }
        let changed = update.activity.is_some() && self.activity.contains(update.source);
        if changed || wake.is_some() {
            self.cancel_gate();
        }
        let activity = changed.then(|| self.activity.evaluate(update.observed_at));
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
        if let (Some(reading), Some(previous)) =
            (update.activity, self.desktop.get_mut(&update.source))
        {
            let status = match reading {
                ActivityObservation::Available { .. } => ActivityStatus::Available,
                ActivityObservation::Unavailable(reason) => ActivityStatus::Unavailable(reason),
            };
            if status != *previous {
                let detail = match &status {
                    ActivityStatus::Available => "ready",
                    ActivityStatus::Unavailable(reason) => reason,
                };
                writeln!(writer,
                    "LG Buddy Monitor: activity source={} available={} last_activity_age_ms={:?} detail={}",
                    desktop_name(update.source),status.is_available(),
                    self.contributions.latest_activity(update.source).map(|at|at.elapsed().as_millis()), detail)?;
                *previous = status;
            }
        }
        Ok(())
    }

    fn flush_inputs<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
    ) -> Result<(), SessionRunnerError> {
        for update in self.contributions.drain() {
            self.apply(writer, dispatcher, update)?;
        }
        Ok(())
    }

    fn message<W: Write, E: SessionActionExecutor>(
        &mut self,
        writer: &mut W,
        dispatcher: &mut SessionEventDispatcher<E>,
        message: RunnerMessage,
    ) -> Result<bool, SessionRunnerError> {
        // Coalesce only contiguous native wake bursts. A combined publication,
        // lock, DPMS or availability change always separates two bursts.
        if let RunnerMessage::Update(update) = &message {
            if self.contributions.collect(update) {
                return Ok(true);
            }
        }
        self.flush_inputs(writer, dispatcher)?;
        match message {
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
        loop {
            if let Ok(message) = self.receiver.try_recv() {
                if !self.message(writer, dispatcher, message)? {
                    return Ok(false);
                }
            } else if self.contributions.has_pending() {
                // A wake can block on the TV. Recheck the channel on return
                // before completing a pull or acting on an expired deadline.
                self.flush_inputs(writer, dispatcher)?;
            } else {
                return Ok(true);
            }
        }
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
            if let Ok(message) = self.receiver.recv_timeout(POLL_INTERVAL) {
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
