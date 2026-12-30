use std::ops::RangeInclusive;
use std::task::{Poll, Waker};

use rand::{Rng, SeedableRng};
use rand_pcg::Pcg64Mcg;
use tracing::{debug, trace};

use crate::config::ShuttleConfig;
use crate::runtime::execution::ExecutionState;

use super::{constant_stepped::ConstantSteppedTimeModel, Duration, Instant, TimeModel, SIMULATED_EPOCH};

/// A time model whose clock moves forward by a random amount at every scheduling decision, and jumps to the next
/// deadline when no task can run.
///
/// At the start of each execution, the model draws an *advance bound* E, log-uniformly from a configured range. Then,
/// at every scheduling decision, the clock moves by an amount drawn uniformly from (0, E], but never past the earliest
/// registered deadline by more than the *overshoot bound* ε. When no task can run, the clock jumps to that deadline
/// plus an amount drawn uniformly from [0, ε], so that timers whose deadlines lie within ε of each other can fire
/// together, and the scheduler then picks among their tasks. Timers fire in deadline order, and never early.
///
/// E is always positive, so time passes while tasks run. For a clock that moves only when no task can run, use
/// [`FrozenTimeModel`](super::frozen::FrozenTimeModel); for one that moves by the same amount at every decision, use
/// [`ConstantSteppedTimeModel`].
///
/// The model seeds its generator with one value from the scheduler at the first scheduling decision of each
/// execution, so an execution replays from its seed or its schedule, E and every advance included. When an execution
/// fails, the model prints E and the virtual time it reached; replay the failure under a model with the same
/// configuration.
///
/// So that a stuck workload still ends, the clock never moves past a configured bound on the virtual time of an
/// execution. When no task can run and every remaining deadline lies beyond the bound, Shuttle reports a deadlock, as
/// it does without timers.
#[derive(Debug)]
pub struct RandomlySteppedTimeModel {
    config: RandomlySteppedConfig,
    inner: ConstantSteppedTimeModel,
    // Set at the first scheduling decision of an execution.
    rng: Option<Pcg64Mcg>,
    advance_bound: std::time::Duration,
    // Set by `pause`: the clock doesn't move at scheduling points until `resume`.
    paused: bool,
    executions: u64,
}

/// The parameters of a [`RandomlySteppedTimeModel`].
#[derive(Clone, Debug)]
pub struct RandomlySteppedConfig {
    /// The range that the advance bound E of each execution is drawn from, log-uniformly. A range of a single value
    /// fixes E.
    pub advance_bound: RangeInclusive<Duration>,
    /// The overshoot bound ε: the most that the clock moves past the earliest deadline.
    pub overshoot: Duration,
    /// The bound on the virtual time of an execution, measured from the start of its clock.
    pub max_virtual_time: Duration,
}

impl Default for RandomlySteppedConfig {
    /// E from 1µs to 100ms, no overshoot, and at most an hour of virtual time per execution.
    fn default() -> Self {
        Self {
            advance_bound: Duration::from_micros(1)..=Duration::from_millis(100),
            overshoot: Duration::ZERO,
            max_virtual_time: Duration::from_secs(3600),
        }
    }
}

impl RandomlySteppedTimeModel {
    /// Creates a model with the given parameters.
    ///
    /// # Panics
    ///
    /// Panics if the range of the advance bound is empty or starts at zero.
    pub fn new(config: RandomlySteppedConfig) -> Self {
        assert!(
            !config.advance_bound.start().is_zero() && config.advance_bound.start() <= config.advance_bound.end(),
            "the range of the advance bound must be non-empty and start above zero, but is {:?}",
            config.advance_bound
        );
        Self {
            config,
            inner: ConstantSteppedTimeModel::new(std::time::Duration::ZERO),
            rng: None,
            advance_bound: std::time::Duration::ZERO,
            paused: false,
            executions: 0,
        }
    }

    fn limit(&self) -> std::time::Duration {
        SIMULATED_EPOCH.saturating_add(self.config.max_virtual_time)
    }

    fn now(&self) -> std::time::Duration {
        self.inner.instant().unwrap_simulated()
    }

    /// Seeds the generator from the scheduler and draws E, at the first scheduling decision of an execution. The
    /// seed comes from the scheduler, so that it is part of the schedule.
    fn start_if_needed(&mut self) -> &mut Pcg64Mcg {
        if self.rng.is_none() {
            let mut rng = Pcg64Mcg::seed_from_u64(ExecutionState::next_u64());
            let (lo, hi) = (
                self.config.advance_bound.start().as_nanos() as f64,
                self.config.advance_bound.end().as_nanos() as f64,
            );
            let nanos = if lo == hi {
                lo
            } else {
                (lo.ln() + rng.gen::<f64>() * (hi.ln() - lo.ln())).exp()
            };
            self.advance_bound = std::time::Duration::from_nanos((nanos as u64).max(1));
            debug!(advance_bound = ?self.advance_bound, "randomly stepped time model: new execution");
            self.rng = Some(rng);
        }
        self.rng.as_mut().unwrap()
    }
}

impl TimeModel for RandomlySteppedTimeModel {
    /// Builds the model from the time model arguments `advance_bound_min_secs`, `advance_bound_max_secs`,
    /// `overshoot_secs` and `max_virtual_time_secs`. An argument that isn't set keeps its value from
    /// [`RandomlySteppedConfig::default`].
    fn build(config: &ShuttleConfig) -> Self {
        let default = RandomlySteppedConfig::default();
        let secs = |key: &str, default: Duration| {
            config
                .time_model_arg::<f64>(key)
                .map_or(default, Duration::from_secs_f64)
        };
        Self::new(RandomlySteppedConfig {
            advance_bound: secs("advance_bound_min_secs", *default.advance_bound.start())
                ..=secs("advance_bound_max_secs", *default.advance_bound.end()),
            overshoot: secs("overshoot_secs", default.overshoot),
            max_virtual_time: secs("max_virtual_time_secs", default.max_virtual_time),
        })
    }

    fn advance_to_next_deadline(&mut self) -> bool {
        // Past the bound on virtual time, nothing is left that could wake a task, so Shuttle reports a deadlock.
        match self.inner.next_deadline() {
            Some(deadline) if deadline <= self.limit() => {
                let jumped = self.inner.advance_to_next_deadline();
                // Land up to ε past the deadline, so that timers with nearby deadlines can fire together. With ε = 0
                // the generator isn't used here, so executions are the same as without an overshoot.
                let overshoot = self.config.overshoot.as_nanos() as u64;
                if overshoot > 0 {
                    let extra = self.start_if_needed().gen_range(0..=overshoot);
                    let now = self.now();
                    let next = now
                        .saturating_add(std::time::Duration::from_nanos(extra))
                        .min(self.limit());
                    self.inner.advance(next - now);
                }
                jumped
            }
            _ => false,
        }
    }

    fn new_execution(&mut self) {
        self.inner.new_execution();
        self.rng = None;
        self.advance_bound = std::time::Duration::ZERO;
        self.paused = false;
        self.executions += 1;
    }

    fn step(&mut self) {
        if self.paused {
            return;
        }
        self.start_if_needed();
        let bound = self.advance_bound.as_nanos() as u64;
        let delta = self.rng.as_mut().unwrap().gen_range(1..=bound);
        let now = self.now();
        let mut next = now.saturating_add(std::time::Duration::from_nanos(delta));
        if let Some(first) = self.inner.next_deadline() {
            next = next.min(first.saturating_add(self.config.overshoot));
        }
        next = next.min(self.limit()).max(now);
        if next > now {
            self.inner.advance(next - now);
            trace!("time step to {:?}", next);
        }
    }

    fn instant(&self) -> Instant {
        self.inner.instant()
    }

    fn pause(&mut self) {
        self.paused = true;
    }

    fn resume(&mut self) {
        self.paused = false;
    }

    fn advance(&mut self, duration: Duration) {
        self.inner.advance(duration);
    }

    fn register_sleep(&mut self, deadline: Instant, id: u64, waker: Waker) -> Poll<()> {
        self.inner.register_sleep(deadline, id, waker)
    }

    fn unregister_sleep(&mut self, id: u64) {
        self.inner.unregister_sleep(id);
    }

    fn take_expired(&mut self) -> Vec<Waker> {
        self.inner.take_expired()
    }
}

impl Drop for RandomlySteppedTimeModel {
    fn drop(&mut self) {
        // A failing execution unwinds the runner, and with it the model. Report its parameters next to the seed.
        if std::thread::panicking() && self.executions > 0 {
            eprintln!(
                "randomly stepped time model: the failing execution had advance bound E = {:?} (overshoot {:?}, \
                 {} timers registered, virtual time {:?}); replay it under the same model configuration: {:?}",
                self.advance_bound,
                self.config.overshoot,
                self.inner.timer_count(),
                self.now().saturating_sub(SIMULATED_EPOCH),
                self.config,
            );
        }
    }
}
