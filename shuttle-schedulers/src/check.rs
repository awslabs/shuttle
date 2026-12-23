use rand::rngs::OsRng;
use rand::RngCore;
use shuttle_engine::scheduler::Scheduler;
use shuttle_engine::time::TimeModel;
use shuttle_engine::{config, PortfolioRunner, Runner, SchedulerKind, ShuttleConfig, TimeModelKind};

#[cfg(feature = "annotation")]
use crate::AnnotationScheduler;
use crate::{
    DfsScheduler, PctScheduler, RandomScheduler, ReplayScheduler, RoundRobinScheduler,
    UncontrolledNondeterminismCheckScheduler, UrwRandomScheduler,
};

/// Run the given function for `iterations` iterations under the default scheduler. The
/// configuration used by this function is overridden with precedence (low to high) default
/// values < shuttle config file < shuttle environment variables. See [`ShuttleConfig`] for
/// details.
pub fn check<F>(f: F, iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    check_with_seed(f, OsRng.next_u64(), iterations);
}

/// Like [`check`], but the random schedulers (URW, random and PCT, including both of those in a
/// portfolio) start from `seed`, so a run can be repeated, or the seeds can come from a library
/// such as proptest. DFS and round-robin don't use a seed, and ignore it.
pub fn check_with_seed<F>(f: F, seed: u64, iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    check_with_config(f, config().clone(), seed, iterations);
}

/// Like [`check_with_seed`], but with `config` in place of [`config()`]. For harnesses such as
/// `shuttle-tokio` that have their own default configuration, and apply the environment to it with
/// `ShuttleConfig::with_env_overrides`.
#[doc(hidden)]
pub fn check_with_config<F>(f: F, mut config: ShuttleConfig, seed: u64, iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    // A time limit replaces both the `iterations` key and the count given in code.
    config.iterations = match config.runner.max_time {
        Some(_) => None,
        None => config.iterations.or(Some(iterations)),
    };
    config.random_seed.get_or_insert(seed);
    match config.scheduler {
        SchedulerKind::Portfolio if config.trace_file.is_none() => {
            assert!(
                config.time_model == TimeModelKind::Default,
                "the portfolio runs only with the default time model"
            );
            let mut runner = PortfolioRunner::new(true, config.runner.clone());
            runner.add(RandomScheduler::build(&config));
            runner.add(PctScheduler::build(&config));
            runner.run(f);
        }
        SchedulerKind::Default | SchedulerKind::Portfolio | SchedulerKind::Urw => {
            run_or_trace::<UrwRandomScheduler, _>(f, config)
        }
        SchedulerKind::Random => run_or_trace::<RandomScheduler, _>(f, config),
        SchedulerKind::Pct => run_or_trace::<PctScheduler, _>(f, config),
        SchedulerKind::Dfs => {
            // Tests may use `shuttle::rand`, so DFS must allow random data.
            config
                .scheduler_args
                .entry("allow_random_data".into())
                .or_insert("true".into());
            run_or_trace::<DfsScheduler, _>(f, config)
        }
        SchedulerKind::RoundRobin => run_or_trace::<RoundRobinScheduler, _>(f, config),
        kind => panic!("`check` doesn't support the {kind:?} scheduler"),
    }
}

/// Run `f` under the scheduler `S` builds from `config`, or replay `config.trace_file` if it is
/// set.
fn run_or_trace<S, F>(f: F, mut config: ShuttleConfig)
where
    S: Scheduler + 'static,
    F: Fn() + Send + Sync + 'static,
{
    if config.trace_file.is_some() {
        // Don't print the schedule on failure; it is already in a file.
        config.runner.failure_persistence = shuttle_engine::FailurePersistence::None;
        config.build_runner(ReplayScheduler::build(&config)).run(f);
    } else {
        config.build_runner(S::build(&config)).run(f);
    }
}

/// [`config()`], with `iterations` if it sets neither `iterations` nor a time limit.
///
/// # Panics
///
/// Panics if `config().scheduler` is neither `Default` nor `kind`, the scheduler the caller runs,
/// unless `trace_file` is set (then no scheduler runs).
fn config_for(kind: SchedulerKind, iterations: Option<usize>) -> ShuttleConfig {
    let mut config = config().clone();
    if config.trace_file.is_none() {
        assert!(
            config.scheduler == SchedulerKind::Default || config.scheduler == kind,
            "the `scheduler` key asks for {:?}, but this function runs {kind:?}",
            config.scheduler
        );
    }
    config.iterations = match config.runner.max_time {
        Some(_) => None,
        None => config.iterations.or(iterations),
    };
    config
}

/// Run the given function under a *uniformly* random scheduler for some number of iterations.
/// Each iteration will run a (potentially) different randomized schedule.
pub fn check_urw<F>(f: F, iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    run_or_trace::<UrwRandomScheduler, _>(f, config_for(SchedulerKind::Urw, Some(iterations)));
}

/// Run the given function under a randomized concurrency scheduler for some number of iterations.
/// Each iteration will run a (potentially) different randomized schedule.
pub fn check_random<F>(f: F, iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    run_or_trace::<RandomScheduler, _>(f, config_for(SchedulerKind::Random, Some(iterations)));
}

/// Run function `f` using `RandomScheduler` initialized with the provided `seed` for the given
/// `iterations`.
/// This makes generating the random seed for each execution independent from `RandomScheduler`.
/// Therefore, this can be used with a library (like proptest) that takes care of generating the
/// random seeds.
pub fn check_random_with_seed<F>(f: F, seed: u64, iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    let mut config = config_for(SchedulerKind::Random, Some(iterations));
    config.random_seed.get_or_insert(seed);
    run_or_trace::<RandomScheduler, _>(f, config);
}

/// Run the given function under a PCT concurrency scheduler for some number of iterations at the
/// given depth. Each iteration will run a (potentially) different randomized schedule.
pub fn check_pct<F>(f: F, iterations: usize, depth: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    let mut config = config_for(SchedulerKind::Pct, Some(iterations));
    config.pct_max_depth.get_or_insert(depth);
    run_or_trace::<PctScheduler, _>(f, config);
}

/// Run the given function under a depth-first-search scheduler until all interleavings have been
/// explored (but if the max_iterations bound is provided, stop after that many iterations).
pub fn check_dfs<F>(f: F, max_iterations: Option<usize>)
where
    F: Fn() + Send + Sync + 'static,
{
    run_or_trace::<DfsScheduler, _>(f, config_for(SchedulerKind::Dfs, max_iterations));
}

/// Run the given function under a scheduler that checks whether the function
/// contains randomness which is not controlled by Shuttle.
/// Each iteration will check a different random schedule and replay that schedule once.
pub fn check_uncontrolled_nondeterminism<F>(f: F, max_iterations: usize)
where
    F: Fn() + Send + Sync + 'static,
{
    let config = config_for(SchedulerKind::Random, Some(max_iterations));
    run_or_trace::<UncontrolledNondeterminismCheckScheduler<RandomScheduler>, _>(f, config);
}

/// Run the given function according to a given encoded schedule, usually produced as the output of
/// a failing Shuttle test case.
///
/// This function allows deterministic replay of a failing schedule, as long as `f` contains no
/// non-determinism other than that introduced by scheduling.
///
/// This is a convenience function for constructing a [`Runner`] that uses
/// [`ReplayScheduler::new_from_encoded`].
pub fn replay<F>(f: F, encoded_schedule: &str)
where
    F: Fn() + Send + Sync + 'static,
{
    let scheduler = ReplayScheduler::new_from_encoded(encoded_schedule);
    let runner = Runner::new(scheduler, Default::default());
    runner.run(f);
}

/// Run the given function according to a schedule saved in the given file, usually produced as the
/// output of a failing Shuttle test case.
///
/// This function allows deterministic replay of a failing schedule, as long as `f` contains no
/// non-determinism other than that introduced by scheduling.
///
/// This is a convenience function for constructing a [`Runner`] that uses
/// [`ReplayScheduler::new_from_file`].
pub fn replay_from_file<F, P>(f: F, path: P)
where
    F: Fn() + Send + Sync + 'static,
    P: AsRef<std::path::Path>,
{
    let scheduler = ReplayScheduler::new_from_file(path).expect("could not load schedule from file");
    let runner = Runner::new(scheduler, Default::default());
    runner.run(f);
}

/// Run the given function according to a given encoded schedule under the given time model, to replay a failure of a
/// test that ran under that time model (see [`Runner::new_with_time_model`]). A schedule replays only under the same
/// time model, configured the same way, as the run that produced it.
///
/// This function allows deterministic replay of a failing schedule, as long as `f` contains no
/// non-determinism other than that introduced by scheduling.
pub fn replay_with_time_model<F>(f: F, encoded_schedule: &str, time_model: impl TimeModel + 'static)
where
    F: Fn() + Send + Sync + 'static,
{
    let scheduler = ReplayScheduler::new_from_encoded(encoded_schedule);
    let runner = Runner::new_with_time_model(scheduler, time_model, Default::default());
    runner.run(f);
}

/// Run the given function according to a schedule saved in the given file under the given time model, to replay a
/// failure of a test that ran under that time model. See [`replay_with_time_model`].
pub fn replay_from_file_with_time_model<F, P>(f: F, path: P, time_model: impl TimeModel + 'static)
where
    F: Fn() + Send + Sync + 'static,
    P: AsRef<std::path::Path>,
{
    let scheduler = ReplayScheduler::new_from_file(path).expect("could not load schedule from file");
    let runner = Runner::new_with_time_model(scheduler, time_model, Default::default());
    runner.run(f);
}

/// Run the given function according to a given encoded schedule, while recording an annotated
/// schedule, for use with the Shuttle Explorer extension.
///
/// This function allows deterministic replay of a failing schedule, as long as `f` contains no
/// non-determinism other than that introduced by scheduling.
///
/// This is a convenience function for constructing a [`Runner`] that uses
/// an [`AnnotationScheduler`] wrapping a replay scheduler created with
/// [`ReplayScheduler::new_from_encoded`].
#[cfg(feature = "annotation")]
pub fn annotate_replay<F>(f: F, encoded_schedule: &str)
where
    F: Fn() + Send + Sync + 'static,
{
    let scheduler_inner = ReplayScheduler::new_from_encoded(encoded_schedule);
    let scheduler = AnnotationScheduler::new(scheduler_inner);
    let runner = Runner::new(scheduler, Default::default());
    runner.run(f);
}
