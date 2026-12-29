//! Observations survive protocol retries. Pending calls, subscriptions and watch
//! IDs belong to the collector and never participate in reconciliation.
use crate::inhibition::InhibitionStatus;
use crate::session::activity::{ActivityObservation, ActivityState, ObservationMode, WakeEvent};
use crate::sources::desktop::{AdapterUpdate, SourceId};
use std::time::Instant;

#[derive(Clone)]
pub(super) enum ManagerReading {
    IsInhibited(bool),
    Absent,
    Unavailable(String),
}

pub(super) enum Observation {
    Watch(Result<ActivityState, String>),
    Input,
    SessionManager(ManagerReading),
    Wake(WakeEvent),
    Disconnected(String),
}

#[derive(Clone, Default)]
pub(super) struct GnomeState {
    watch: Option<(Instant, Result<ActivityState, String>)>,
    manager: Option<(Instant, ManagerReading)>,
    // Only a confirmed clear ends a previously observed inhibition.
    needs_pull: bool,
    measurement_failures: u8,
    // A wake belongs only to the current observation, even at equal timestamps.
    wake: Option<WakeEvent>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct GnomeContributions {
    activity: Option<(Instant, ActivityObservation)>,
    inhibition: Option<(Instant, InhibitionStatus)>,
    wake: Option<WakeEvent>,
}

fn reconcile(state: &GnomeState) -> GnomeContributions {
    let activity = state.watch.as_ref().map(|(at, result)| {
        let reading = match result {
            Ok(reading) => ActivityObservation::Available {
                state: *reading,
                mode: if state.needs_pull {
                    ObservationMode::PushWithPull
                } else {
                    ObservationMode::Push
                },
            },
            Err(reason) => ActivityObservation::Unavailable(reason.clone()),
        };
        (*at, reading)
    });
    let inhibition = state.manager.as_ref().map(|(at, reading)| {
        let status = match reading {
            ManagerReading::IsInhibited(true) => InhibitionStatus::Inhibited,
            ManagerReading::IsInhibited(false) => InhibitionStatus::Clear,
            ManagerReading::Absent => InhibitionStatus::Absent,
            ManagerReading::Unavailable(reason) => InhibitionStatus::Unavailable(reason.clone()),
        };
        (*at, status)
    });
    GnomeContributions {
        activity,
        inhibition,
        wake: state.wake,
    }
}

impl GnomeState {
    pub(super) fn needs_pull(&self) -> bool {
        self.needs_pull
    }

    pub(super) fn measurement(
        &mut self,
        at: Instant,
        last: Option<Instant>,
    ) -> Option<AdapterUpdate> {
        let reading = match last {
            Some(last) => ActivityState::LastActiveAt(last),
            None => {
                self.measurement_failures = self.measurement_failures.saturating_add(1);
                if self.measurement_failures != 2 {
                    return None;
                }
                ActivityState::Unknown
            }
        };
        Some(self.observe(at, Observation::Watch(Ok(reading))))
    }

    fn record(&mut self, at: Instant, observation: Observation) {
        self.wake = None;
        match observation {
            Observation::Watch(result) => {
                if !matches!(result, Ok(ActivityState::Unknown)) {
                    self.measurement_failures = 0;
                }
                self.watch = Some((at, result));
            }
            Observation::Input => {
                self.wake = Some(WakeEvent::IndependentInput);
                self.watch = Some((at, Ok(ActivityState::Active)));
                self.measurement_failures = 0;
            }
            Observation::SessionManager(reading) => {
                if let ManagerReading::IsInhibited(inhibited) = reading {
                    // Mutter restarts its idle counter on release. Keep the
                    // input time when returning to push, including on recovery.
                    if self.needs_pull && !inhibited {
                        if let Some((input_at, Ok(state @ ActivityState::Active))) = &mut self.watch
                        {
                            *state = ActivityState::LastActiveAt(*input_at);
                        }
                    }
                    self.needs_pull = inhibited;
                }
                self.manager = Some((at, reading));
            }
            Observation::Wake(event) => self.wake = Some(event),
            Observation::Disconnected(reason) => {
                self.measurement_failures = 0;
                self.watch = Some((at, Err(reason.clone())));
                self.manager = Some((at, ManagerReading::Unavailable(reason)));
            }
        }
    }

    pub(super) fn observe(&mut self, at: Instant, observation: Observation) -> AdapterUpdate {
        // Select fields by observation, never by equality of clocks or values.
        // Two services can answer at the same instant, and even an unchanged
        // SessionManager result refreshes the age of the reading.
        let previous = self.needs_pull;
        let watch = matches!(
            observation,
            Observation::Watch(_) | Observation::Input | Observation::Disconnected(_)
        );
        let manager = matches!(
            observation,
            Observation::SessionManager(_) | Observation::Disconnected(_)
        );
        self.record(at, observation);
        let current = reconcile(self);
        let mut update = AdapterUpdate::new(SourceId::Gnome, at);
        if watch || (previous != self.needs_pull && matches!(self.watch, Some((_, Ok(_))))) {
            update.activity = current.activity.map(|(_, reading)| reading);
        }
        if manager {
            update.inhibition = current.inhibition.map(|(_, status)| status);
        }
        update.wake = current.wake;
        update
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_readings_produce_the_same_contributions_in_either_order() {
        let at = Instant::now();
        let mut watch_first = GnomeState::default();
        assert_eq!(reconcile(&watch_first), GnomeContributions::default());
        let watch = || Observation::Watch(Ok(ActivityState::Unknown));
        let inhibited = || Observation::SessionManager(ManagerReading::IsInhibited(true));
        let ready = watch_first.observe(at, watch());
        assert!(ready.activity.is_some());
        assert_eq!(ready.inhibition, None);
        let report = watch_first.observe(at, inhibited());
        assert_eq!(
            report.activity,
            Some(ActivityObservation::Available {
                state: ActivityState::Unknown,
                mode: ObservationMode::PushWithPull
            })
        );
        assert_eq!(report.inhibition, Some(InhibitionStatus::Inhibited));

        let mut manager_first = GnomeState::default();
        let first = manager_first.observe(at, inhibited());
        assert_eq!(first.activity, None);
        assert_eq!(first.inhibition, report.inhibition);
        assert_eq!(manager_first.observe(at, watch()).activity, report.activity);
        assert_eq!(reconcile(&watch_first), reconcile(&manager_first));
    }

    #[test]
    fn each_wake_is_an_event_and_refreshes_never_replay_it() {
        let at = Instant::now();
        let mut state = GnomeState::default();
        for event in [
            WakeEvent::ProviderActive,
            WakeEvent::WakeRequested,
            WakeEvent::IndependentInput,
            WakeEvent::IndependentInput,
        ] {
            let update = state.observe(at, Observation::Wake(event));
            assert_eq!(update.wake, Some(event));
            assert_eq!(update.activity, None);
            assert_eq!(update.inhibition, None);
        }
        let update = state.observe(
            at,
            Observation::SessionManager(ManagerReading::IsInhibited(false)),
        );
        assert_eq!(update.wake, None);
        assert_eq!(reconcile(&state).wake, None);
    }
}
