use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    Started,
    Busy(usize),
    AlreadyClosing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Closing,
}

#[derive(Debug)]
struct State {
    phase: Phase,
    active: usize,
}

#[derive(Debug, Clone)]
pub struct WorkLifecycleGate {
    state: Arc<Mutex<State>>,
}

impl Default for WorkLifecycleGate {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkLifecycleGate {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                phase: Phase::Running,
                active: 0,
            })),
        }
    }

    pub fn try_acquire(&self) -> Option<WorkLease> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.phase != Phase::Running {
            return None;
        }
        state.active = state.active.checked_add(1)?;
        Some(WorkLease {
            state: self.state.clone(),
            released: false,
        })
    }

    pub fn active_count(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    pub fn is_accepting(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).phase == Phase::Running
    }

    pub fn try_begin_closing_if_idle(&self) -> CloseDecision {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.phase == Phase::Closing {
            return CloseDecision::AlreadyClosing;
        }
        if state.active != 0 {
            return CloseDecision::Busy(state.active);
        }
        state.phase = Phase::Closing;
        CloseDecision::Started
    }

    pub fn begin_closing(&self) -> usize {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = Phase::Closing;
        state.active
    }
}

#[derive(Debug)]
pub struct WorkLease {
    state: Arc<Mutex<State>>,
    released: bool,
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(state.active > 0, "work lease counter underflow");
        state.active = state.active.saturating_sub(1);
        self.released = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn lease_counts_until_drop_and_closing_rejects_new_work() {
        let gate = WorkLifecycleGate::new();
        let lease = gate.try_acquire().expect("running gate admits work");
        assert_eq!(gate.active_count(), 1);
        assert_eq!(gate.try_begin_closing_if_idle(), CloseDecision::Busy(1));
        drop(lease);
        assert_eq!(gate.active_count(), 0);
        assert_eq!(gate.try_begin_closing_if_idle(), CloseDecision::Started);
        assert!(!gate.is_accepting());
        assert!(gate.try_acquire().is_none());
        assert_eq!(
            gate.try_begin_closing_if_idle(),
            CloseDecision::AlreadyClosing
        );
    }

    #[test]
    fn force_closing_is_idempotent_and_keeps_existing_leases_counted() {
        let gate = WorkLifecycleGate::new();
        let lease = gate.try_acquire().unwrap();
        assert_eq!(gate.begin_closing(), 1);
        assert_eq!(gate.begin_closing(), 1);
        assert!(gate.try_acquire().is_none());
        drop(lease);
        assert_eq!(gate.active_count(), 0);
    }

    #[test]
    fn lease_releases_during_unwind() {
        let gate = WorkLifecycleGate::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _lease = gate.try_acquire().unwrap();
            panic!("simulated worker panic");
        }));
        assert!(result.is_err());
        assert_eq!(gate.active_count(), 0);
    }

    #[test]
    fn acquire_and_idle_close_are_linearizable() {
        for _ in 0..128 {
            let gate = WorkLifecycleGate::new();
            let barrier = Arc::new(Barrier::new(3));
            let acquire_gate = gate.clone();
            let acquire_barrier = barrier.clone();
            let acquire = thread::spawn(move || {
                acquire_barrier.wait();
                acquire_gate.try_acquire()
            });
            let close_gate = gate.clone();
            let close_barrier = barrier.clone();
            let close = thread::spawn(move || {
                close_barrier.wait();
                close_gate.try_begin_closing_if_idle()
            });
            barrier.wait();
            let lease = acquire.join().unwrap();
            let decision = close.join().unwrap();
            match (lease, decision) {
                (Some(lease), CloseDecision::Busy(1)) => drop(lease),
                (None, CloseDecision::Started) => {}
                outcome => panic!("non-linearizable gate outcome: {outcome:?}"),
            }
            assert_eq!(gate.active_count(), 0);
        }
    }
}
