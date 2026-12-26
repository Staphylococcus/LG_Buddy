use std::time::{Duration, Instant};

use super::activity::ActivityEvaluation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InactivityObservation {
    DesktopActivityObserved,
    ProviderActive,
    WakeRequested,
    UserActivityObserved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InactivityDecision {
    BlankNow,
    TimedPowerOffNow,
    RestoreNow,
    NoOp,
}

/// Ignore independent input briefly after a lock-triggered blank so input from
/// disengaging from the machine cannot immediately undo the blank.
pub(crate) const POST_LOCK_ACTIVITY_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InactivityPhase {
    Unknown,
    Active,
    BlankRequested,
    Blanked,
    InactiveWithoutEscalation,
    TimedPowerOffAttempted,
}

/// Desired state for the runner to reconcile with the Activity facade.
/// Start or cancel a query only when `query_pending` changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityRequests {
    pub idle_interval: Duration,
    pub query_pending: bool,
    pub watch_input_from: Option<Instant>,
}

enum Deadline {
    Query,
    Blank,
    PowerOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InactivityEngine {
    #[cfg(test)]
    pub(crate) update_count: usize,
    blank_after: Duration,
    started_at: Instant,
    measured_activity: Option<Instant>,
    native_available: bool,
    needs_pull: bool,
    inhibition_blocks: bool,
    last_query_at: Option<Instant>,
    query_pending: bool,
    power_off_after: Duration,
    power_off_at: Option<Instant>,
    phase: InactivityPhase,
    restore_pending: bool,
    session_locked_since: Option<Instant>,
    lock_activity_floor: Option<Instant>,
    post_lock_activity_grace_until: Option<Instant>,
    latest_independent_activity_at: Option<Instant>,
    activity_floor: Option<Instant>,
}

impl InactivityEngine {
    pub const DEFAULT_POWER_OFF_AFTER: Duration = Duration::from_secs(5 * 60);

    pub fn new(blank_after: Duration, started_at: Instant) -> Self {
        Self::new_with_power_off_after(blank_after, Self::DEFAULT_POWER_OFF_AFTER, started_at)
    }

    pub fn new_with_power_off_after(
        blank_after: Duration,
        power_off_after: Duration,
        started_at: Instant,
    ) -> Self {
        Self {
            blank_after,
            started_at,
            #[cfg(test)]
            update_count: 0,
            measured_activity: None,
            native_available: true,
            needs_pull: false,
            inhibition_blocks: false,
            last_query_at: None,
            query_pending: false,
            power_off_after,
            power_off_at: None,
            phase: InactivityPhase::Unknown,
            restore_pending: false,
            session_locked_since: None,
            lock_activity_floor: None,
            post_lock_activity_grace_until: None,
            latest_independent_activity_at: None,
            activity_floor: None,
        }
    }

    pub fn new_with_restore_pending(blank_after: Duration, started_at: Instant) -> Self {
        Self::new_with_restore_pending_and_power_off_after(
            blank_after,
            Self::DEFAULT_POWER_OFF_AFTER,
            started_at,
        )
    }

    pub fn new_with_restore_pending_and_power_off_after(
        blank_after: Duration,
        power_off_after: Duration,
        started_at: Instant,
    ) -> Self {
        Self {
            power_off_at: Some(started_at + power_off_after),
            phase: InactivityPhase::Blanked,
            restore_pending: true,
            ..Self::new_with_power_off_after(blank_after, power_off_after, started_at)
        }
    }

    fn awaiting_idle(&self) -> bool {
        matches!(
            self.phase,
            InactivityPhase::Unknown | InactivityPhase::Active
        )
    }

    pub fn activity_requests(&self) -> ActivityRequests {
        ActivityRequests {
            idle_interval: self.blank_after,
            query_pending: self.query_pending,
            watch_input_from: (!self.awaiting_idle()).then(|| {
                self.activity_floor
                    .max(self.post_lock_activity_grace_until)
                    .unwrap_or(self.started_at)
            }),
        }
    }

    /// Reconcile one source publication before deciding whether to restore.
    pub(crate) fn observe_update(
        &mut self,
        activity: Option<ActivityEvaluation>,
        inhibition: Option<bool>,
        wake: Option<(InactivityObservation, Instant)>,
    ) -> InactivityDecision {
        #[cfg(test)]
        {
            self.update_count += 1;
        }
        if let Some(activity) = activity {
            self.observe_evaluation(&activity);
        }
        if let Some(blocks) = inhibition {
            self.observe_inhibition(blocks);
        }
        wake.map_or(InactivityDecision::NoOp, |(kind, at)| {
            self.observe_activity(kind, at)
        })
    }

    pub(crate) fn cancel_activity_query(&mut self) {
        self.query_pending = false;
    }

    /// The facade can refine or withdraw its estimate. Only accepted wake
    /// observations advance the input floor or restore the picture.
    pub fn observe_evaluation(&mut self, activity: &ActivityEvaluation) {
        self.measured_activity = activity.latest_activity;
        self.native_available = activity.native_available;
        self.needs_pull = activity.needs_pull;
        if !self.native_available || !self.needs_pull {
            self.query_pending = false;
        }
    }

    /// A change in the maintained gate affects sampling, not activity time.
    pub fn observe_inhibition(&mut self, blocks_blanking: bool) {
        self.inhibition_blocks = blocks_blanking;
        if blocks_blanking {
            self.query_pending = false;
        }
    }

    /// Apply published updates before completing the batch. Even when a pull
    /// reports no change, another source can still report ongoing activity.
    pub fn complete_activity_query(
        &mut self,
        completed_at: Instant,
        evaluate: impl FnOnce(Instant) -> ActivityEvaluation,
    ) {
        if !self.query_pending {
            return;
        }
        self.query_pending = false;
        self.last_query_at = Some(completed_at);
        self.observe_evaluation(&evaluate(completed_at));
    }

    fn next_deadline(&self) -> Option<(Instant, Deadline)> {
        if !self.awaiting_idle() {
            return self.power_off_at.map(|at| (at, Deadline::PowerOff));
        }
        if !self.native_available || self.query_pending {
            return None;
        }

        let last_active = self
            .measured_activity
            .max(self.activity_floor)
            .unwrap_or(self.started_at);
        let blank_at = last_active + self.blank_after;
        if self.needs_pull && !self.inhibition_blocks {
            // New input restarts the interval. Otherwise halve the time
            // remaining after the last reply, leaving expiry to the gate.
            let from = self.last_query_at.unwrap_or(last_active).max(last_active);
            let remaining = blank_at.saturating_duration_since(from);
            let spacing = Duration::from_secs(1).min(self.blank_after / 10);
            let delay = (remaining / 2).max(spacing);
            if delay < remaining {
                return Some((from + delay, Deadline::Query));
            }
        }
        Some((blank_at, Deadline::Blank))
    }

    pub fn time_until_action(&self, now: Instant) -> Option<Duration> {
        self.next_deadline()
            .map(|(at, _)| at.saturating_duration_since(now))
    }

    pub fn timed_power_off_pending(&self) -> bool {
        self.phase == InactivityPhase::Blanked && self.power_off_at.is_some()
    }

    /// Register a provider-idle observation (for example, the OS blanking the
    /// display) at its observation instant.
    ///
    /// A fresh observation (at or after the current activity floor) advances
    /// the activity floor even when already blanked, so older input cannot
    /// undo the latest system blank or cancel its power-off countdown. It
    /// requests blanking only while active or unknown; repeated observations
    /// preserve an existing countdown. Older observations are ignored.
    pub fn observe_provider_idle(&mut self, observed_at: Instant) -> InactivityDecision {
        // A delayed system-blank observation older than activity already handled
        // is stale: it must not re-blank or cancel a newer activity's deadlines.
        if self.activity_floor.is_some_and(|floor| observed_at < floor) {
            return InactivityDecision::NoOp;
        }
        // Refresh ordering even if the TV is already blanked, without changing
        // its phase or power-off deadline.
        self.activity_floor = Some(observed_at);
        if !self.awaiting_idle() {
            return InactivityDecision::NoOp;
        }
        self.phase = InactivityPhase::BlankRequested;
        self.query_pending = false;
        InactivityDecision::BlankNow
    }

    pub fn complete_blank(&mut self, succeeded: bool, completed_at: Instant) {
        if self.phase != InactivityPhase::BlankRequested {
            return;
        }

        if succeeded {
            self.phase = InactivityPhase::Blanked;
            self.restore_pending = true;
            self.power_off_at = Some(completed_at + self.power_off_after);
        } else {
            self.phase = InactivityPhase::InactiveWithoutEscalation;
            self.power_off_at = None;
        }
    }

    pub fn observe_activity(
        &mut self,
        observation: InactivityObservation,
        observed_at: Instant,
    ) -> InactivityDecision {
        if self.activity_floor.is_some_and(|floor| observed_at < floor) {
            return InactivityDecision::NoOp;
        }
        let independent_activity = matches!(
            observation,
            InactivityObservation::DesktopActivityObserved
                | InactivityObservation::UserActivityObserved
        );
        if independent_activity {
            self.latest_independent_activity_at = Some(
                self.latest_independent_activity_at
                    .map_or(observed_at, |latest| latest.max(observed_at)),
            );
        }

        if self.session_locked_since.is_some()
            && matches!(
                observation,
                InactivityObservation::ProviderActive | InactivityObservation::WakeRequested
            )
        {
            return InactivityDecision::NoOp;
        }

        let inactive = !self.awaiting_idle();
        if inactive
            && independent_activity
            && self
                .post_lock_activity_grace_until
                .is_some_and(|grace_until| observed_at < grace_until)
        {
            return InactivityDecision::NoOp;
        }

        if inactive
            && self
                .lock_activity_floor
                .is_some_and(|locked_at| !independent_activity || observed_at <= locked_at)
        {
            return InactivityDecision::NoOp;
        }

        self.activity_floor = Some(observed_at);

        match self.phase {
            InactivityPhase::BlankRequested
            | InactivityPhase::Blanked
            | InactivityPhase::InactiveWithoutEscalation
            | InactivityPhase::TimedPowerOffAttempted => {
                self.phase = InactivityPhase::Active;
                self.restore_pending = false;
                self.power_off_at = None;
                self.lock_activity_floor = None;
                InactivityDecision::RestoreNow
            }
            InactivityPhase::Unknown => {
                self.phase = InactivityPhase::Active;
                if self.restore_pending
                    || observation != InactivityObservation::DesktopActivityObserved
                {
                    self.restore_pending = false;
                    InactivityDecision::RestoreNow
                } else {
                    InactivityDecision::NoOp
                }
            }
            InactivityPhase::Active => InactivityDecision::NoOp,
        }
    }

    /// Recheck all current contributions at blanking expiry, even if a
    /// cancelled pull left no reply. Query deadlines request a fresh reading
    /// directly, without refreshing a cached Active.
    pub fn observe_deadline(
        &mut self,
        now: Instant,
        evaluate: impl FnOnce() -> ActivityEvaluation,
        can_blank: impl FnOnce() -> bool,
    ) -> InactivityDecision {
        if matches!(self.next_deadline(), Some((at, Deadline::Blank)) if at <= now) {
            self.observe_evaluation(&evaluate());
        }
        self.observe_time(now, can_blank)
    }

    /// Process the current schedule without an Activity facade.
    pub fn observe_time(
        &mut self,
        observed_at: Instant,
        can_blank: impl FnOnce() -> bool,
    ) -> InactivityDecision {
        let Some((_, deadline)) = self.next_deadline().filter(|(at, _)| *at <= observed_at) else {
            return InactivityDecision::NoOp;
        };
        match deadline {
            Deadline::Query => {
                self.query_pending = true;
                // Even if cancelled, the request counts towards the rate cap.
                self.last_query_at = Some(observed_at);
                InactivityDecision::NoOp
            }
            Deadline::Blank => {
                if !can_blank() {
                    return InactivityDecision::NoOp;
                }
                self.phase = InactivityPhase::BlankRequested;
                self.lock_activity_floor = self.session_locked_since;
                self.activity_floor = Some(observed_at);
                InactivityDecision::BlankNow
            }
            Deadline::PowerOff => {
                self.phase = InactivityPhase::TimedPowerOffAttempted;
                self.power_off_at = None;
                InactivityDecision::TimedPowerOffNow
            }
        }
    }

    pub fn observe_lock(&mut self, observed_at: Instant) -> InactivityDecision {
        if self.session_locked_since.is_some() {
            return InactivityDecision::NoOp;
        }

        self.session_locked_since = Some(observed_at);
        let grace_until = observed_at + POST_LOCK_ACTIVITY_GRACE;
        if self
            .latest_independent_activity_at
            .is_some_and(|activity_at| activity_at >= grace_until)
        {
            self.lock_activity_floor = None;
            self.post_lock_activity_grace_until = None;
            return InactivityDecision::NoOp;
        }
        self.lock_activity_floor = Some(observed_at);
        self.post_lock_activity_grace_until = Some(grace_until);

        if !self.awaiting_idle() {
            return InactivityDecision::NoOp;
        }

        self.phase = InactivityPhase::BlankRequested;
        self.query_pending = false;
        InactivityDecision::BlankNow
    }

    pub fn observe_unlock(&mut self) {
        self.session_locked_since = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InactivityDecision, InactivityEngine, InactivityObservation, POST_LOCK_ACTIVITY_GRACE,
    };
    use std::time::{Duration, Instant};

    fn test_engine(started_at: Instant) -> InactivityEngine {
        InactivityEngine::new(Duration::from_secs(5), started_at)
    }

    #[test]
    fn boolean_gate_is_consulted_only_when_idle_and_does_not_consume_denied_deadline() {
        let start = Instant::now();
        let mut engine = test_engine(start);
        assert_eq!(
            engine.observe_time(start, || panic!("not idle")),
            InactivityDecision::NoOp
        );
        let before = engine;
        let due = start + Duration::from_secs(5);
        assert_eq!(engine.observe_time(due, || false), InactivityDecision::NoOp);
        assert_eq!(
            engine, before,
            "inhibition must not change activity or phase"
        );
        assert_eq!(engine.time_until_action(due), Some(Duration::ZERO));
        assert_eq!(
            engine.observe_time(due + Duration::from_secs(2), || true),
            InactivityDecision::BlankNow
        );
        assert_eq!(
            engine.observe_time(due + Duration::from_secs(3), || panic!("already requested")),
            InactivityDecision::NoOp
        );
    }

    #[test]
    fn input_rearms_a_denied_deadline_and_explicit_lock_bypasses_the_gate() {
        let start = Instant::now();
        let mut engine = test_engine(start);
        let due = start + Duration::from_secs(5);
        assert_eq!(engine.observe_time(due, || false), InactivityDecision::NoOp);
        engine.observe_activity(InactivityObservation::UserActivityObserved, due);
        assert_eq!(
            engine.observe_time(due + Duration::from_secs(1), || panic!(
                "input postponed blanking"
            )),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_lock(due + Duration::from_secs(1)),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, due);
        assert_eq!(
            engine.observe_time(due + InactivityEngine::DEFAULT_POWER_OFF_AFTER, || panic!(
                "post-blank policy is independent"
            )),
            InactivityDecision::TimedPowerOffNow
        );
    }

    #[test]
    fn timeout_blanks_once() {
        let started_at = Instant::now();
        let mut engine = test_engine(started_at);

        assert_eq!(
            engine.observe_time(started_at + Duration::from_millis(4_999), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(6), || true),
            InactivityDecision::NoOp
        );
    }

    #[test]
    fn desktop_activity_resets_the_timeout() {
        let started_at = Instant::now();
        let mut engine = test_engine(started_at);

        assert_eq!(
            engine.observe_activity(
                InactivityObservation::DesktopActivityObserved,
                started_at + Duration::from_secs(4),
            ),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(9), || true),
            InactivityDecision::BlankNow
        );
    }

    #[test]
    fn owned_blank_restores_on_first_desktop_activity_after_restart() {
        let started_at = Instant::now();
        let mut engine =
            InactivityEngine::new_with_restore_pending(Duration::from_secs(5), started_at);

        assert_eq!(
            engine.observe_activity(
                InactivityObservation::DesktopActivityObserved,
                started_at + Duration::from_secs(1),
            ),
            InactivityDecision::RestoreNow
        );
    }

    #[test]
    fn restart_with_owned_blank_starts_a_fresh_power_off_grace_period() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_restore_pending_and_power_off_after(
            Duration::from_secs(5),
            Duration::from_secs(5),
            started_at,
        );

        assert_eq!(
            engine.observe_time(started_at + Duration::from_millis(4_999), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::TimedPowerOffNow
        );
    }

    #[test]
    fn successful_blank_schedules_one_power_off_from_completion_time() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(5),
            Duration::from_secs(5),
            started_at,
        );

        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at + Duration::from_secs(7));
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(11), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(12), || true),
            InactivityDecision::TimedPowerOffNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(20), || true),
            InactivityDecision::NoOp
        );
    }

    #[test]
    fn failed_or_skipped_blank_never_schedules_power_off() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(5),
            Duration::from_secs(5),
            started_at,
        );

        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(false, started_at + Duration::from_secs(5));
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(30), || true),
            InactivityDecision::NoOp
        );
        assert!(!engine.timed_power_off_pending());
    }

    #[test]
    fn activity_at_power_off_deadline_cancels_before_timeout_is_observed() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(5),
            Duration::from_secs(5),
            started_at,
        );
        let deadline = started_at + Duration::from_secs(10);

        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at + Duration::from_secs(5));
        assert_eq!(
            engine.observe_activity(InactivityObservation::UserActivityObserved, deadline),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_time(deadline, || true),
            InactivityDecision::NoOp
        );
    }

    #[test]
    fn system_blank_before_idle_deadline_uses_the_same_post_blank_policy() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(30),
            Duration::from_secs(5),
            started_at,
        );

        assert_eq!(
            engine.time_until_action(started_at),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            engine.observe_provider_idle(started_at),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at);
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::TimedPowerOffNow
        );
    }

    #[test]
    fn activity_after_system_blank_rearms_the_native_idle_deadline() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(30),
            Duration::from_secs(5),
            started_at,
        );

        assert_eq!(
            engine.observe_provider_idle(started_at),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at);
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::ProviderActive,
                started_at + Duration::from_secs(1),
            ),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(30), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.time_until_action(started_at + Duration::from_secs(1)),
            Some(Duration::from_secs(30))
        );
        // A later OS blank still uses the same blanking path before that deadline.
        assert_eq!(
            engine.observe_provider_idle(started_at + Duration::from_secs(2)),
            InactivityDecision::BlankNow
        );
    }

    #[test]
    fn fresh_activity_allows_one_attempt_in_the_next_idle_cycle() {
        let started_at = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(1),
            Duration::from_secs(1),
            started_at,
        );

        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(1), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at + Duration::from_secs(1));
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(2), || true),
            InactivityDecision::TimedPowerOffNow
        );
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                started_at + Duration::from_secs(3),
            ),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(4), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at + Duration::from_secs(4));
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::TimedPowerOffNow
        );
    }

    #[test]
    fn auxiliary_activity_resets_the_timeout_and_restores_after_blank() {
        let started_at = Instant::now();
        let mut engine = test_engine(started_at);
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );

        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                started_at + Duration::from_secs(6),
            ),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(10), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(11), || true),
            InactivityDecision::BlankNow
        );
    }

    #[test]
    fn wake_and_provider_activity_reset_the_same_timeout() {
        let started_at = Instant::now();

        for observation in [
            InactivityObservation::ProviderActive,
            InactivityObservation::WakeRequested,
        ] {
            let mut engine = test_engine(started_at);
            assert_eq!(
                engine.observe_activity(observation, started_at + Duration::from_secs(4)),
                InactivityDecision::RestoreNow
            );
            assert_eq!(
                engine.observe_time(started_at + Duration::from_secs(5), || true),
                InactivityDecision::NoOp
            );
            assert_eq!(
                engine.observe_time(started_at + Duration::from_secs(9), || true),
                InactivityDecision::BlankNow
            );
        }
    }

    #[test]
    fn stale_activity_cannot_move_the_deadline_back() {
        let started_at = Instant::now();
        let mut engine = test_engine(started_at);

        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                started_at + Duration::from_secs(4),
            ),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                started_at + Duration::from_secs(2),
            ),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(7), || true),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(9), || true),
            InactivityDecision::BlankNow
        );
    }

    #[test]
    fn idle_phase_has_no_pending_timeout() {
        let started_at = Instant::now();
        let mut engine = test_engine(started_at);

        assert_eq!(
            engine.time_until_action(started_at),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );
        assert_eq!(engine.time_until_action(started_at), None);
    }

    #[test]
    fn lock_blanks_immediately_once_and_activity_at_the_grace_boundary_can_restore() {
        let started_at = Instant::now();
        let mut engine = test_engine(started_at);
        let locked_at = started_at + Duration::from_secs(1);

        assert_eq!(engine.observe_lock(locked_at), InactivityDecision::BlankNow);
        assert_eq!(engine.observe_lock(locked_at), InactivityDecision::NoOp);
        assert_eq!(engine.time_until_action(started_at), None);
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::DesktopActivityObserved,
                locked_at + POST_LOCK_ACTIVITY_GRACE,
            ),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(7), || true),
            InactivityDecision::BlankNow
        );
    }

    #[test]
    fn lock_grace_suppresses_pre_lock_and_immediate_independent_activity() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(1);

        for observation in [
            InactivityObservation::DesktopActivityObserved,
            InactivityObservation::UserActivityObserved,
        ] {
            let mut engine = test_engine(started_at);
            assert_eq!(engine.observe_lock(locked_at), InactivityDecision::BlankNow);
            engine.complete_blank(true, locked_at);

            for observed_at in [
                locked_at - Duration::from_millis(1),
                locked_at + Duration::from_millis(1),
            ] {
                assert_eq!(
                    engine.observe_activity(observation, observed_at),
                    InactivityDecision::NoOp
                );
                assert!(engine.timed_power_off_pending());
            }
        }
    }

    #[test]
    fn lock_grace_accepts_independent_activity_at_and_after_the_boundary() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(1);

        for observation in [
            InactivityObservation::DesktopActivityObserved,
            InactivityObservation::UserActivityObserved,
        ] {
            for observed_at in [
                locked_at + POST_LOCK_ACTIVITY_GRACE,
                locked_at + POST_LOCK_ACTIVITY_GRACE + Duration::from_millis(1),
            ] {
                let mut engine = test_engine(started_at);
                assert_eq!(engine.observe_lock(locked_at), InactivityDecision::BlankNow);
                engine.complete_blank(true, locked_at);

                assert_eq!(
                    engine.observe_activity(observation, observed_at),
                    InactivityDecision::RestoreNow
                );
                assert!(!engine.timed_power_off_pending());
            }
        }
    }

    #[test]
    fn lock_grace_applies_when_the_screen_is_already_blanked() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(6);
        let mut engine = test_engine(started_at);

        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(5), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, started_at + Duration::from_secs(5));
        assert!(engine.timed_power_off_pending());

        assert_eq!(engine.observe_lock(locked_at), InactivityDecision::NoOp);
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                locked_at + Duration::from_millis(1),
            ),
            InactivityDecision::NoOp
        );
        assert!(engine.timed_power_off_pending());
    }

    #[test]
    fn activity_inside_the_grace_processed_before_lock_does_not_prevent_blanking() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(1);

        for observation in [
            InactivityObservation::DesktopActivityObserved,
            InactivityObservation::UserActivityObserved,
        ] {
            let mut engine = test_engine(started_at);
            assert_eq!(
                engine.observe_activity(
                    observation,
                    locked_at + POST_LOCK_ACTIVITY_GRACE - Duration::from_millis(1),
                ),
                if observation == InactivityObservation::DesktopActivityObserved {
                    InactivityDecision::NoOp
                } else {
                    InactivityDecision::RestoreNow
                }
            );
            assert_eq!(engine.observe_lock(locked_at), InactivityDecision::BlankNow);
        }
    }

    #[test]
    fn activity_at_the_grace_boundary_processed_before_lock_keeps_the_screen_active() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(1);
        let activity_at = locked_at + POST_LOCK_ACTIVITY_GRACE;
        let mut engine = test_engine(started_at);

        assert_eq!(
            engine.observe_activity(InactivityObservation::DesktopActivityObserved, activity_at,),
            InactivityDecision::NoOp
        );
        assert_eq!(engine.observe_lock(locked_at), InactivityDecision::NoOp);
        assert_eq!(
            engine.time_until_action(activity_at),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn provider_unlock_signals_do_not_restore_a_lock_blank() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(1);
        let mut engine = test_engine(started_at);

        assert_eq!(engine.observe_lock(locked_at), InactivityDecision::BlankNow);
        for observation in [
            InactivityObservation::WakeRequested,
            InactivityObservation::ProviderActive,
        ] {
            assert_eq!(
                engine.observe_activity(observation, started_at + Duration::from_secs(2)),
                InactivityDecision::NoOp
            );
        }

        engine.observe_unlock();
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::ProviderActive,
                started_at + Duration::from_secs(3),
            ),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                started_at + Duration::from_secs(3),
            ),
            InactivityDecision::RestoreNow
        );
    }

    #[test]
    fn timeout_while_locked_keeps_the_independent_activity_gate() {
        let started_at = Instant::now();
        let locked_at = started_at + Duration::from_secs(1);
        let mut engine = test_engine(started_at);

        assert_eq!(engine.observe_lock(locked_at), InactivityDecision::BlankNow);
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::DesktopActivityObserved,
                started_at + Duration::from_secs(2),
            ),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_time(started_at + Duration::from_secs(7), || true),
            InactivityDecision::BlankNow
        );
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::WakeRequested,
                started_at + Duration::from_secs(8),
            ),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                started_at + Duration::from_secs(8),
            ),
            InactivityDecision::RestoreNow
        );
    }
    #[test]
    fn delayed_input_cannot_undo_a_newer_blank_or_extend_to_delivery_time() {
        let start = Instant::now();
        let mut engine = InactivityEngine::new(Duration::from_secs(1), start);
        assert_eq!(
            engine.observe_time(start + Duration::from_secs(1), || true),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, start + Duration::from_secs(1));
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::DesktopActivityObserved,
                start + Duration::from_millis(500)
            ),
            InactivityDecision::NoOp
        );
        assert!(engine.timed_power_off_pending());
        let input_at = start + Duration::from_millis(1500);
        assert_eq!(
            engine.observe_activity(InactivityObservation::UserActivityObserved, input_at),
            InactivityDecision::RestoreNow
        );
        assert_eq!(
            engine.observe_activity(InactivityObservation::DesktopActivityObserved, start),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.observe_time(input_at + Duration::from_secs(1), || true),
            InactivityDecision::BlankNow
        );
    }

    #[test]
    fn system_blank_floor_rejects_delayed_pre_blank_activity() {
        // Models a system blank observed at t=10 followed by delivery of input
        // observed at t=9 (native activity drained ahead of the queued message).
        let start = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(60),
            Duration::from_secs(5),
            start,
        );
        assert_eq!(
            engine.observe_provider_idle(start + Duration::from_secs(10)),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, start + Duration::from_secs(10));
        assert!(engine.timed_power_off_pending());
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::DesktopActivityObserved,
                start + Duration::from_secs(9)
            ),
            InactivityDecision::NoOp,
            "input observed before the system blank must not restore it"
        );
        assert!(
            engine.timed_power_off_pending(),
            "stale input must not cancel the power-off countdown"
        );
    }

    #[test]
    fn delayed_system_blank_after_newer_activity_is_rejected() {
        // Newer activity handled at t=5 raises the activity floor; a queued
        // system blank observed earlier (t=3) must not re-blank or reset the
        // deadline.
        let start = Instant::now();
        let mut engine = InactivityEngine::new(Duration::from_secs(60), start);
        engine.observe_activity(
            InactivityObservation::UserActivityObserved,
            start + Duration::from_secs(5),
        );
        assert_eq!(
            engine.observe_provider_idle(start + Duration::from_secs(3)),
            InactivityDecision::NoOp,
            "a stale system blank must not override newer activity"
        );
        assert_eq!(
            engine.time_until_action(start),
            Some(Duration::from_secs(65)),
            "the newer activity's idle deadline is preserved"
        );
    }

    #[test]
    fn fresh_activity_restores_after_a_system_blank() {
        let start = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(60),
            Duration::from_secs(5),
            start,
        );
        assert_eq!(
            engine.observe_provider_idle(start + Duration::from_secs(10)),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, start + Duration::from_secs(10));
        assert!(engine.timed_power_off_pending());
        assert_eq!(
            engine.observe_activity(
                InactivityObservation::UserActivityObserved,
                start + Duration::from_secs(12)
            ),
            InactivityDecision::RestoreNow
        );
        assert!(!engine.timed_power_off_pending());
    }

    #[test]
    fn repeated_system_blank_preserves_the_original_deadline() {
        let start = Instant::now();
        let mut engine = InactivityEngine::new_with_power_off_after(
            Duration::from_secs(60),
            Duration::from_secs(3),
            start,
        );
        assert_eq!(
            engine.observe_provider_idle(start + Duration::from_secs(2)),
            InactivityDecision::BlankNow
        );
        engine.complete_blank(true, start + Duration::from_secs(2));
        // A later repeated observation is a no-op and never restarts the countdown.
        assert_eq!(
            engine.observe_provider_idle(start + Duration::from_secs(4)),
            InactivityDecision::NoOp
        );
        assert_eq!(
            engine.time_until_action(start + Duration::from_secs(2)),
            Some(Duration::from_secs(3)),
            "the power-off deadline is anchored to the first blank completion"
        );
    }

    #[test]
    fn later_system_blank_rejects_delayed_input_without_restarting_countdown() {
        for initial_blank_is_system in [false, true] {
            let start = Instant::now();
            let mut engine = InactivityEngine::new_with_power_off_after(
                Duration::from_secs(10),
                Duration::from_secs(30),
                start,
            );
            let initial_blank_at = start + Duration::from_secs(10);
            let decision = if initial_blank_is_system {
                engine.observe_provider_idle(initial_blank_at)
            } else {
                engine.observe_time(initial_blank_at, || true)
            };
            assert_eq!(decision, InactivityDecision::BlankNow);
            engine.complete_blank(true, start + Duration::from_secs(11));

            // A later OS blank must not repeat the TV command, but input
            // captured before that observation must no longer restore it.
            let later_blank_at = start + Duration::from_secs(20);
            assert_eq!(
                engine.observe_provider_idle(later_blank_at),
                InactivityDecision::NoOp
            );
            assert_eq!(
                engine.observe_activity(
                    InactivityObservation::DesktopActivityObserved,
                    start + Duration::from_secs(15),
                ),
                InactivityDecision::NoOp
            );

            // Out-of-order blank delivery must not lower the activity floor.
            assert_eq!(
                engine.observe_provider_idle(start + Duration::from_secs(18)),
                InactivityDecision::NoOp
            );
            assert_eq!(
                engine.observe_activity(
                    InactivityObservation::UserActivityObserved,
                    start + Duration::from_secs(19),
                ),
                InactivityDecision::NoOp
            );
            assert!(engine.timed_power_off_pending());
            assert_eq!(
                engine.time_until_action(later_blank_at),
                Some(Duration::from_secs(21)),
                "the original power-off deadline remains at t=41"
            );

            assert_eq!(
                engine.observe_activity(
                    InactivityObservation::DesktopActivityObserved,
                    start + Duration::from_secs(25),
                ),
                InactivityDecision::RestoreNow,
                "input after the latest blank must still restore normally"
            );
            assert!(!engine.timed_power_off_pending());
        }
    }
}

#[cfg(test)]
mod scheduling_tests;
