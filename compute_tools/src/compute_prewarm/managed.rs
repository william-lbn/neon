//! Tracks one original Compute-local task. Callers hold the Compute state lock.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum State {
    Admitted,
    Running,
    StopRequested,
    LocalExited,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct Revision(pub u64, pub u64);

#[derive(Clone, Debug)]
pub(crate) struct ManagedPrewarm<K> {
    current: Option<(Revision, K, State)>,
    provider_scoped: bool,
}

impl<K> Default for ManagedPrewarm<K> {
    fn default() -> Self {
        Self { current: None, provider_scoped: false }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Admission {
    New,
    Replay(State),
    Stale,
    Busy,
}

impl<K: PartialEq> ManagedPrewarm<K> {
    pub(super) fn admit(&self, revision: Revision, key: &K, provider_scoped: bool) -> Admission {
        let Some((latest_revision, latest_key, state)) = &self.current else {
            return Admission::New;
        };
        if revision == *latest_revision && key == latest_key && self.provider_scoped == provider_scoped {
            return Admission::Replay(*state);
        }
        if revision <= *latest_revision {
            return Admission::Stale;
        }
        if *state != State::LocalExited {
            return Admission::Busy;
        }
        Admission::New
    }

    pub(super) fn begin(&mut self, revision: Revision, key: K, provider_scoped: bool) {
        self.current = Some((revision, key, State::Admitted));
        self.provider_scoped = provider_scoped;
    }

    pub(super) fn state(&self, key: &K) -> State {
        match &self.current {
            Some((_, current, state)) if current == key => *state,
            _ => State::Unknown,
        }
    }

    pub(super) fn tracks(&self, key: &K) -> bool {
        self.current.as_ref().is_some_and(|(_, current, _)| current == key)
    }

    pub(super) fn request_stop(&mut self, key: &K) -> bool {
        match &mut self.current {
            Some((_, current, state @ (State::Admitted | State::Running | State::StopRequested))) if current == key => {
                *state = State::StopRequested;
                true
            }
            _ => false,
        }
    }

    pub(super) fn worker_started(&mut self, key: &K) {
        if let Some((_, current, state @ State::Admitted)) = &mut self.current {
            if current == key {
                *state = State::Running;
            }
        }
    }

    pub(super) fn worker_finished(&mut self, key: &K, locally_exited: bool) {
        if let Some((_, current, state)) = &mut self.current {
            if current == key && matches!(state, State::Admitted | State::Running | State::StopRequested) {
                *state = if locally_exited { State::LocalExited } else { State::Unknown };
            }
        }
    }

    pub(super) fn confirm_observed_exit(&mut self) {
        // Called in the same lock acquisition as successful original-witness confirmation.
        if let Some((_, _, state @ State::Unknown)) = &mut self.current {
            *state = State::LocalExited;
        }
    }

    pub(super) fn owns_active_worker(&self) -> bool {
        self.current.as_ref().is_some_and(|(_, _, state)| matches!(state, State::Admitted | State::Running | State::StopRequested))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_start_and_stop_responses_replay_the_original_task() {
        let mut tasks = ManagedPrewarm::default();
        let revision = Revision(3, 2);
        assert_eq!(tasks.admit(revision, &"original", true), Admission::New);
        tasks.begin(revision, "original", true);
        assert_eq!(tasks.admit(revision, &"original", true), Admission::Replay(State::Admitted));
        assert_eq!(tasks.admit(revision, &"original", false), Admission::Stale);
        assert_eq!(tasks.admit(revision, &"foreign", true), Admission::Stale);
        assert!(!tasks.request_stop(&"foreign"));
        assert!(tasks.request_stop(&"original"));
        tasks.worker_started(&"original");
        assert!(tasks.request_stop(&"original"));
        assert!(tasks.owns_active_worker());
        assert_eq!(tasks.admit(revision, &"original", true), Admission::Replay(State::StopRequested));
        assert_eq!(tasks.admit(Revision(4, 1), &"successor", true), Admission::Busy);
    }

    #[test]
    fn only_confirmed_local_exit_admits_the_successor() {
        let mut tasks = ManagedPrewarm::default();
        let original = Revision(3, 2);
        let next = Revision(3, 4);
        tasks.begin(original, "original", false);
        tasks.worker_started(&"original");
        tasks.worker_finished(&"foreign", true);
        assert_eq!(tasks.state(&"original"), State::Running);
        tasks.worker_finished(&"original", false);
        assert_eq!(tasks.state(&"original"), State::Unknown);
        assert_eq!(tasks.admit(next, &"next", false), Admission::Busy);
        tasks.confirm_observed_exit();
        assert_eq!(tasks.state(&"original"), State::LocalExited);
        assert_eq!(tasks.admit(next, &"next", false), Admission::New);
        tasks.begin(next, "next", false);
        assert!(!tasks.tracks(&"original"));
        assert!(tasks.tracks(&"next"));
        assert_eq!(tasks.state(&"original"), State::Unknown);
        assert_eq!(tasks.admit(original, &"original", false), Admission::Stale);
        assert!(!tasks.request_stop(&"original"));
        tasks.worker_finished(&"original", true);
        assert_eq!(tasks.state(&"next"), State::Admitted);
    }

    #[test]
    fn another_process_cannot_recover_the_previous_task_from_an_empty_record() {
        let mut original = ManagedPrewarm::default();
        original.begin(Revision(3, 2), "original", false);
        let mut replacement = ManagedPrewarm::default();
        assert!(original.tracks(&"original"));
        assert!(!replacement.tracks(&"original"));
        assert!(!replacement.request_stop(&"original"));
        assert_eq!(replacement.state(&"original"), State::Unknown);
    }
}
