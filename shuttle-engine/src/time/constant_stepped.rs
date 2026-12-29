use std::{
    cmp::max,
    collections::{BTreeMap, HashMap},
    task::{Poll, Waker},
};

use tracing::trace;

use super::{Duration, Instant, TimeModel, SIMULATED_EPOCH};
use crate::config::ShuttleConfig;

// Timers are ordered by deadline, and then by id, which is creation order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SleepKey {
    deadline: std::time::Duration,
    sleep_id: u64,
}

/// A time model where time advances by a constant amount for each scheduling step
#[derive(Clone, Debug)]
pub struct ConstantSteppedTimeModel {
    step_size: std::time::Duration,
    current_time: std::time::Duration,
    waiters: BTreeMap<SleepKey, Waker>,
    // Index registrations by id so resetting or cancelling a timer also removes its old deadline.
    sleep_keys: HashMap<u64, SleepKey>,
    // Set by `pause`: the clock doesn't move at scheduling points until `resume`.
    paused: bool,
}

impl ConstantSteppedTimeModel {
    /// Create a ConstantSteppedTimeModel
    pub fn new(step_size: std::time::Duration) -> Self {
        Self {
            step_size,
            current_time: SIMULATED_EPOCH,
            waiters: BTreeMap::new(),
            sleep_keys: HashMap::new(),
            paused: false,
        }
    }

    /// The earliest registered deadline, if any timer is registered.
    pub(crate) fn next_deadline(&self) -> Option<std::time::Duration> {
        self.waiters.first_key_value().map(|(key, _)| key.deadline)
    }

    /// The number of registered timers.
    pub(crate) fn timer_count(&self) -> usize {
        self.waiters.len()
    }
}

impl TimeModel for ConstantSteppedTimeModel {
    fn build(config: &ShuttleConfig) -> Self {
        let step: f64 = config
            .time_model_arg("step_secs")
            .expect("the constant_stepped time model needs the `step_secs` time model argument");
        Self::new(std::time::Duration::from_secs_f64(step))
    }

    fn pause(&mut self) {
        self.paused = true;
    }

    fn resume(&mut self) {
        self.paused = false;
    }

    fn step(&mut self) {
        // A frozen clock doesn't need a trace event at every scheduling point.
        if self.step_size.is_zero() || self.paused {
            return;
        }
        self.current_time = self.current_time.saturating_add(self.step_size);
        trace!("time step to {:?}", self.current_time);
    }

    fn needs_step(&self) -> bool {
        !self.step_size.is_zero()
    }

    fn new_execution(&mut self) {
        *self = Self::new(self.step_size);
    }

    fn instant(&self) -> Instant {
        Instant::Simulated(self.current_time)
    }

    fn advance_to_next_deadline(&mut self) -> bool {
        if let Some((key, _)) = self.waiters.first_key_value() {
            self.current_time = max(self.current_time, key.deadline);
            true
        } else {
            false
        }
    }

    fn advance(&mut self, dur: Duration) {
        self.current_time = self.current_time.saturating_add(dur);
    }

    fn register_sleep(&mut self, deadline: Instant, sleep_id: u64, waker: Waker) -> Poll<()> {
        let deadline = deadline.unwrap_simulated();
        if deadline <= self.current_time {
            self.unregister_sleep(sleep_id);
            return Poll::Ready(());
        }

        let key = SleepKey { deadline, sleep_id };
        if let Some(previous) = self.sleep_keys.insert(sleep_id, key) {
            if previous != key {
                self.waiters.remove(&previous);
            }
        }
        self.waiters.insert(key, waker);

        Poll::Pending
    }

    fn unregister_sleep(&mut self, sleep_id: u64) {
        if let Some(key) = self.sleep_keys.remove(&sleep_id) {
            self.waiters.remove(&key);
        }
    }

    fn take_expired(&mut self) -> Vec<Waker> {
        let mut expired = Vec::new();
        while let Some(entry) = self.waiters.first_entry() {
            if entry.key().deadline > self.current_time {
                break;
            }
            let (key, waker) = entry.remove_entry();
            self.sleep_keys.remove(&key.sleep_id);
            expired.push(waker);
        }
        expired
    }
}
