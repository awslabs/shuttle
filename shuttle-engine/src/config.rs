use crate::runtime::runner::Runner;
use crate::scheduler::Scheduler;
use crate::time::{
    constant_stepped::ConstantSteppedTimeModel, frozen::FrozenTimeModel, randomly_stepped::RandomlySteppedTimeModel,
    TimeModel,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::OnceLock;

/// Configuration parameters for Shuttle. The global configuration, read from a file and the
/// environment, is [`ShuttleConfig`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Config {
    /// Stack size allocated for each thread
    pub stack_size: usize,

    /// How to persist schedules when a test fails
    ///
    /// The key is `none`, `print`, `file`, or `file:<dir>` for files in `<dir>`. The `trace_dir`
    /// key (`SHUTTLE_TRACE_DIR`) also sets `file:<dir>`, unless `failure_persistence` is set in the
    /// same file or the environment.
    pub failure_persistence: FailurePersistence,

    /// Maximum number of steps a single iteration of a test can take, and how to react when the
    /// limit is reached
    ///
    /// The key is a number of steps to fail after, `continue:<steps>` to continue after that many
    /// steps instead, or `none`.
    pub max_steps: MaxSteps,

    /// Time limit for an entire test. If set, calls to [`crate::runtime::runner::Runner::run`] will return when the time
    /// limit is exceeded or the [`Scheduler`] chooses to stop (e.g.,
    /// by hitting its maximum number of iterations), whichever comes first. This time limit will
    /// not abort a currently running test iteration; the limit is only checked between iterations.
    ///
    /// The key is `timeout_secs` (`SHUTTLE_TIMEOUT_SECS`), a number of seconds. With a time limit,
    /// the `check` functions run as many iterations as fit in it.
    #[serde(rename = "timeout_secs", with = "seconds")]
    pub max_time: Option<std::time::Duration>,

    /// Whether to silence warnings about Shuttle behaviors that may miss bugs or introduce false
    /// positives:
    /// 1. Unsound implementation of `atomic` may miss bugs
    /// 2. `lazy_static` values are dropped at the end of an execution
    pub silence_warnings: bool,

    /// Whether to call the `Span::record()` method to update the step count (`i`) of the `Span`
    /// containing the `TaskId` and the current step count for the given `TaskId`.
    /// If `false`, this `Span` will look like this: `step{task=1}`, and if `true`, this `Span`
    /// will look something like this: `step{task=1 i=3 i=9 i=12}`, or, if a `Subscriber` which
    /// overwrites on calls to `span.record()` is used, something like this:
    /// ```text
    /// step{task=1 i=3}
    /// step{task=1 i=9}
    /// step{task=1 i=12}
    /// ```
    /// The reason this is a config option is that the most popular tracing `Subscriber`s, ie
    /// `tracing_subscriber::fmt`, appends to the span on calls to `record()` (instead of
    /// overwriting), which results in traces which are hard to read if the task is scheduled more
    /// than a few times.
    /// Thus: set `record_steps_in_span` to `true` if you want "append behavior", or if you are using
    /// a `Subscriber` which overwrites on calls to `record()` and want to display the current step
    /// count.
    pub record_steps_in_span: bool,

    /// The config to define how to handle ungraceful shutdowns, ie. when the test panics.
    ///
    /// Its fields are keys of their own: `immediately_return_on_panic` and
    /// `continuation_function_behavior` (`drop` or `leak`).
    #[serde(flatten, deserialize_with = "via_config")]
    pub ungraceful_shutdown_config: UngracefulShutdownConfig,
}

/// The global configuration of Shuttle: a [`Config`], and the settings that choose and configure
/// schedulers (see [`Scheduler::build`]).
///
/// # Setting the configuration from a file or the environment
///
/// [`config()`] is the configuration that Shuttle's `check` functions run with: [`ShuttleConfig::default`],
/// with the keys set in a TOML file and in environment variables replacing its fields. Each key
/// is a field name below, except where the field says otherwise. Each layer overrides the one
/// before it:
/// 1. [`ShuttleConfig::default`]'s values.
/// 2. A TOML file, if there is one. By default this is `shuttle.toml` in the current directory
///    (the package root under `cargo test`). A non-empty `SHUTTLE_CONFIG_FILE` names another file,
///    which must then exist.
/// 3. Environment variables, named `SHUTTLE_<KEY>`, for example `SHUTTLE_RANDOM_SEED=42`. Empty ones
///    count as unset.
///
/// These two are equivalent:
///
/// ```toml
/// # shuttle.toml
/// random_seed = 42
/// max_steps = "continue:10000"
/// silence_warnings = true
/// ```
///
/// ```text
/// SHUTTLE_RANDOM_SEED=42 SHUTTLE_MAX_STEPS=continue:10000 SHUTTLE_SILENCE_WARNINGS=1
/// ```
///
/// Values are converted by the `config` crate: for example, a flag (a `bool` field) can be `true`,
/// `1`, `yes` or `on`, and `false`, `0`, `no` or `off`. A value that can't be converted makes
/// Shuttle panic.
///
/// [`config()`] is read once and cached, so changing an environment variable while a process runs
/// has no effect. The one exception is `SHUTTLE_ANNOTATION_FILE`, which is read again each time
/// (see [`annotation_file`](ShuttleConfig::annotation_file)).
///
/// Keys that Shuttle doesn't know are ignored, in the file as well as in the environment, so check
/// the spelling of keys in `shuttle.toml`.
///
/// # Example
///
/// [`example-shuttle.toml`](https://github.com/awslabs/shuttle/blob/main/shuttle-engine/example-shuttle.toml)
/// sets every key:
///
#[doc = concat!("```toml\n", include_str!("../example-shuttle.toml"), "```")]
///
/// It is this configuration:
///
/// ```
/// # use shuttle_engine::{MaxSteps, SchedulerKind, TimeModelKind};
/// # std::env::set_var("SHUTTLE_CONFIG_FILE", concat!(env!("CARGO_MANIFEST_DIR"), "/example-shuttle.toml"));
/// let config = shuttle_engine::config();
/// assert_eq!(config.runner.max_steps, MaxSteps::ContinueAfter(100_000));
/// assert_eq!(config.scheduler, SchedulerKind::Pct);
/// assert_eq!(config.pct_max_depth, Some(4));
/// assert_eq!(config.time_model, TimeModelKind::ConstantStepped);
/// assert_eq!(config.scheduler_arg::<bool>("newest_first"), Some(true));
/// assert_eq!(config.time_model_arg::<f64>("step_secs"), Some(0.001));
/// ```
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct ShuttleConfig {
    /// The configuration of the runner. Its fields are keys of their own.
    #[serde(flatten, deserialize_with = "via_config")]
    pub runner: Config,

    /// Capture each task's backtrace and show it in failure messages. This is costly, so use it only
    /// when debugging.
    pub capture_backtrace: bool,

    /// Seed for the random, PCT and URW schedulers, replacing any seed given in code. TOML integers
    /// are signed, so in a file, put seeds above `i64::MAX` in quotes.
    pub random_seed: Option<u64>,

    /// Where an `AnnotationScheduler` writes its output, `annotated.json` if unset. Unlike the other
    /// keys, `SHUTTLE_ANNOTATION_FILE` is read again each time output is written.
    pub annotation_file: Option<PathBuf>,

    /// A file the random scheduler writes each iteration's seed to.
    pub always_persist_seed: Option<PathBuf>,

    /// For the `check` functions: the number of iterations, replacing the count given in code.
    pub iterations: Option<usize>,

    /// For `check`: the scheduler to run. The other `check_*` functions panic if it names a
    /// scheduler other than `default` or theirs, unless `trace_file` is set.
    pub scheduler: SchedulerKind,

    /// For the `check` functions: the time model to run with. A schedule replays only under the
    /// time model it was found with, so `trace_file` replays under this one too.
    pub time_model: TimeModelKind,

    /// For the `check` functions: the depth for the PCT scheduler, replacing the depth given in
    /// code (3 for `check`).
    pub pct_max_depth: Option<usize>,

    /// For the `check` functions: replay the schedule in this file instead of exploring. Failure
    /// persistence is turned off while replaying, since the schedule is already in a file.
    pub trace_file: Option<PathBuf>,

    /// For `shuttle-tokio` tests: install a tracing subscriber that discards all output.
    pub hide_trace: bool,

    /// For `shuttle-tokio`: the maximum number of ticks a `tokio::time::Interval` produces,
    /// unlimited (`usize::MAX`) by default.
    pub interval_ticks: usize,

    /// Arguments for [`Scheduler::build`] that no other field
    /// covers, read with [`ShuttleConfig::scheduler_arg`]. In `shuttle.toml` a table, or, as in the
    /// environment, comma-separated `key=value` pairs: `SHUTTLE_SCHEDULER_ARGS=depth=4,fast=true`.
    #[serde(deserialize_with = "scheduler_args")]
    pub scheduler_args: BTreeMap<String, String>,

    /// Arguments for [`TimeModel::build`], as `scheduler_args` are
    /// for schedulers, read with [`ShuttleConfig::time_model_arg`]:
    /// `SHUTTLE_TIME_MODEL_ARGS=step_secs=0.001`.
    #[serde(deserialize_with = "scheduler_args")]
    pub time_model_args: BTreeMap<String, String>,
}

std::thread_local! {
    pub static UNGRACEFUL_SHUTDOWN_CONFIG: Cell<UngracefulShutdownConfig> = const { Cell::new(UngracefulShutdownConfig::new()) };
}

#[derive(Copy, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
/// What to do with what the unfinished tasks of a failed execution leave behind: the functions of
/// the tasks that never ran, and the futures of the future tasks that are waiting to be polled.
/// The stacks of a failed execution's other unfinished tasks are always leaked, and its task-local
/// values and statics are always dropped. Panics while dropping any of them are ignored, so that
/// the failure is what gets reported.
///
/// Modelled as a non-exhaustive enum because there are a couple of unimplemented behaviors, such as
/// returning the continuation function, or sending the function to a "sacrificial" thread to be dropped
pub enum ContinuationFunctionBehavior {
    /// Drop them, each on its task's own stack and as that task.
    Drop,
    /// Leak them.
    Leak,
}

impl ContinuationFunctionBehavior {
    /// Create a new default `ContinuationFunctionBehavior`
    pub const fn new() -> Self {
        // This is the default because most Shuttle tests are not written in a "collect" mode, meaning
        // the volume of leaks is low, and because we already default to leaking the continuation itself (via
        // `force_reset`), which is a much bigger memory leak.
        Self::Leak
    }

    /// Whether this leaks what it applies to, rather than dropping it.
    pub(crate) const fn leaks(self) -> bool {
        match self {
            Self::Drop => false,
            Self::Leak => true,
        }
    }
}

impl Default for ContinuationFunctionBehavior {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Copy, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
/// The config to define how to handle ungraceful shutdowns, ie. when the test panics.
pub struct UngracefulShutdownConfig {
    /// By default (when this is `false`) when a task panics we will serialize the schedule, then
    /// continue scheduling until the panicking task has fully unwound its stack, and only then return.
    /// This is somewhat wasteful, and also exposes us to more chances of having the entire test abort,
    /// as we are running test code with `std::thread::panicking` (thus a second panic will be an abort).
    /// Setting this to `true` will cause scheduling to stop as soon as a task panics. Note that the chance of
    /// an abort (after serializing the schedule) is still present, as we will resume the unwind, and may panic
    /// while calling drop handlers.
    pub immediately_return_on_panic: bool,

    /// What to do with the functions of a failed execution's tasks that never ran, and with the
    /// futures of its future tasks that are waiting to be polled (see
    /// [`ContinuationFunctionBehavior`]).
    pub continuation_function_behavior: ContinuationFunctionBehavior,
}

impl UngracefulShutdownConfig {
    /// Create a new default `UngracefulShutdownConfig`
    pub const fn new() -> Self {
        Self {
            immediately_return_on_panic: false,
            continuation_function_behavior: ContinuationFunctionBehavior::new(),
        }
    }
}

impl Default for UngracefulShutdownConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// The step bound of the default configuration.
pub(crate) const DEFAULT_MAX_STEPS: usize = 1_000_000;

impl Config {
    /// Create a new default configuration
    pub fn new() -> Self {
        Self {
            // 2 MiB, the same as a thread from `std::thread::spawn`, so that code under test runs
            // out of stack where it would on a std thread.
            stack_size: 2 * 1024 * 1024,
            failure_persistence: FailurePersistence::Print,
            max_steps: MaxSteps::FailAfter(DEFAULT_MAX_STEPS),
            max_time: None,
            silence_warnings: false,
            record_steps_in_span: false,
            ungraceful_shutdown_config: UngracefulShutdownConfig::default(),
        }
    }
}

impl ShuttleConfig {
    /// A [`Runner`] for `scheduler` with `runner` and `time_model` from this configuration.
    pub fn build_runner<S: Scheduler + 'static>(&self, scheduler: S) -> Runner<S> {
        let config = self.runner.clone();
        match self.time_model {
            TimeModelKind::Default => Runner::new(scheduler, config),
            TimeModelKind::Frozen => Runner::new_with_time_model(scheduler, FrozenTimeModel::build(self), config),
            TimeModelKind::ConstantStepped => {
                Runner::new_with_time_model(scheduler, ConstantSteppedTimeModel::build(self), config)
            }
            TimeModelKind::RandomlyStepped => {
                Runner::new_with_time_model(scheduler, RandomlySteppedTimeModel::build(self), config)
            }
        }
    }

    /// The scheduler argument `key` parsed as a `T`, or `None` if it isn't set.
    ///
    /// # Panics
    ///
    /// Panics if the argument can't be parsed as a `T`.
    pub fn scheduler_arg<T: FromStr>(&self, key: &str) -> Option<T> {
        parse_arg(&self.scheduler_args, "scheduler", key)
    }

    /// The time model argument `key` parsed as a `T`, as [`scheduler_arg`](Self::scheduler_arg).
    pub fn time_model_arg<T: FromStr>(&self, key: &str) -> Option<T> {
        parse_arg(&self.time_model_args, "time model", key)
    }

    /// This configuration with the keys set in the settings file and in `SHUTTLE_*` environment
    /// variables replacing its fields (see [`ShuttleConfig`]). Fields whose keys aren't set keep their
    /// value.
    ///
    /// # Panics
    ///
    /// Panics if the settings file can't be read (including a file named by `SHUTTLE_CONFIG_FILE`
    /// that doesn't exist) or parsed, or if it or an environment variable has a value that is not
    /// valid.
    ///
    /// This is not part of the public API, and may change or go away: it is public only for
    /// `shuttle-tokio`, whose defaults differ from Shuttle's. Use [`config()`].
    #[doc(hidden)]
    pub fn with_env_overrides(self) -> Self {
        let (path, required) = config_file();
        self.layered(&path, required).unwrap_or_else(|err| {
            // The value could come from the file or from the environment, so name both.
            panic!(
                "invalid Shuttle configuration (from {} and the `SHUTTLE_*` environment variables): {err}",
                path.display()
            )
        })
    }

    /// This configuration, then the file at `path`, then the environment.
    fn layered(self, path: &Path, required: bool) -> Result<Self, ::config::ConfigError> {
        let file = ::config::File::from(path)
            .format(::config::FileFormat::Toml)
            .required(required);
        // No separator: `SHUTTLE_MAX_STEPS` maps to `max_steps`, as the keys are flat. No
        // `try_parsing`: it would read seeds above `i64::MAX` as `f64` and lose precision.
        let env = ::config::Environment::with_prefix(ENV_PREFIX)
            .prefix_separator("_")
            .ignore_empty(true);
        ::config::Config::builder()
            .add_source(::config::Config::try_from(&self)?)
            .add_source(layer(file)?)
            .add_source(layer(env)?)
            .build()?
            .try_deserialize()
    }
}

/// The configuration that Shuttle's `check` functions run with: [`ShuttleConfig::default`] with the
/// settings file and the `SHUTTLE_*` environment variables applied (see [`ShuttleConfig`]). It is read the first
/// time this is called and cached after that.
///
/// # Panics
///
/// Panics if the settings file can't be read (including a file named by `SHUTTLE_CONFIG_FILE` that
/// doesn't exist) or parsed, or if it or an environment variable has a value that is not valid.
pub fn config() -> &'static ShuttleConfig {
    static CONFIG: OnceLock<ShuttleConfig> = OnceLock::new();
    CONFIG.get_or_init(|| ShuttleConfig::default().with_env_overrides())
}

impl Default for ShuttleConfig {
    fn default() -> Self {
        Self {
            runner: Config::new(),
            capture_backtrace: false,
            random_seed: None,
            annotation_file: None,
            always_persist_seed: None,
            iterations: None,
            scheduler: SchedulerKind::Default,
            time_model: TimeModelKind::Default,
            pct_max_depth: None,
            trace_file: None,
            hide_trace: false,
            interval_ticks: usize::MAX,
            scheduler_args: BTreeMap::new(),
            time_model_args: BTreeMap::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// Specifies how to persist schedules when a Shuttle test fails
///
/// By default, schedules are printed to stdout/stderr, and can be replayed using `replay`.
/// Optionally, they can instead be persisted to a file and replayed using `replay_from_file`,
/// which can be useful if the schedule is too large to conveniently include in a call to
/// `replay`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailurePersistence {
    /// Do not persist failing schedules
    None,
    /// Print failing schedules to stdout/stderr
    Print,
    /// Persist schedules as files in the given directory, or the current directory if None.
    File(Option<std::path::PathBuf>),
}

/// Specifies an upper bound on the number of steps a single iteration of a Shuttle test can take,
/// and how to react when the bound is reached.
///
/// A "step" is an atomic region (all the code between two yieldpoints). For example, all the
/// (non-concurrency-operation) code between acquiring and releasing a `Mutex` is a single step.
/// Shuttle can bound the maximum number of steps a single test iteration can take to prevent
/// infinite loops. If the bound is hit, the test can either fail (`FailAfter`) or continue to the
/// next iteration (`ContinueAfter`).
///
/// The steps bound can be used to protect against livelock and fairness issues. For example, if a
/// thread is waiting for another thread to make progress, but the chosen `Scheduler` never
/// schedules that thread, a livelock occurs and the test will not terminate without a step bound.
///
/// By default, Shuttle fails a test after 1,000,000 steps.
///
/// The bound applies to the destructors that run when an execution is torn down too, whose
/// scheduling points count as steps: a destructor that spins fails the test. Under `ContinueAfter`,
/// they get at least the default 1,000,000 steps, because teardown cannot stop and continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MaxSteps {
    /// Do not enforce any bound on the maximum number of steps
    None,
    /// Fail the test (by panicking) after the given number of steps
    FailAfter(usize),
    /// When the given number of steps is reached, stop the current iteration of the test and
    /// begin a new iteration
    ContinueAfter(usize),
}

impl Serialize for FailurePersistence {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => serializer.serialize_str("none"),
            Self::Print => serializer.serialize_str("print"),
            Self::File(None) => serializer.serialize_str("file"),
            Self::File(Some(dir)) => serializer.serialize_str(&format!("file:{}", dir.display())),
        }
    }
}

impl<'de> Deserialize<'de> for FailurePersistence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "none" => Ok(Self::None),
            "print" => Ok(Self::Print),
            "file" => Ok(Self::File(None)),
            _ => match value.strip_prefix("file:") {
                Some(dir) => Ok(Self::File(Some(dir.into()))),
                None => Err(serde::de::Error::custom(format!(
                    "{value:?} is not `none`, `print`, `file` or `file:<dir>`"
                ))),
            },
        }
    }
}

impl Serialize for MaxSteps {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => serializer.serialize_str("none"),
            Self::FailAfter(steps) => serializer.serialize_u64(*steps as u64),
            Self::ContinueAfter(steps) => serializer.serialize_str(&format!("continue:{steps}")),
        }
    }
}

impl<'de> Deserialize<'de> for MaxSteps {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A number of steps to fail after, as `Serialize` writes it, or a string.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Steps {
            Number(usize),
            Text(String),
        }
        let value = match Steps::deserialize(deserializer)? {
            Steps::Number(steps) => return Ok(Self::FailAfter(steps)),
            Steps::Text(value) => value,
        };
        let (continue_after, steps) = match value.strip_prefix("continue:") {
            Some(steps) => (true, steps),
            None if value == "none" => return Ok(Self::None),
            None => (false, value.as_str()),
        };
        let steps = steps.parse().map_err(|_| {
            serde::de::Error::custom(format!(
                "{value:?} is not a number of steps, `continue:<steps>` or `none`"
            ))
        })?;
        Ok(if continue_after {
            Self::ContinueAfter(steps)
        } else {
            Self::FailAfter(steps)
        })
    }
}

/// Which time model the `check` functions run with (see [`crate::time`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TimeModelKind {
    /// Shuttle's default time model, the one [`Runner::new`] uses
    #[serde(alias = "DEFAULT")]
    Default,
    /// [`FrozenTimeModel`]
    #[serde(alias = "FROZEN")]
    Frozen,
    /// [`ConstantSteppedTimeModel`], whose
    /// step is the `step_secs` time model argument
    #[serde(alias = "CONSTANT_STEPPED")]
    ConstantStepped,
    /// [`RandomlySteppedTimeModel`], configured by the time model arguments that
    /// [`RandomlySteppedTimeModel::build`](crate::time::TimeModel::build) reads
    #[serde(alias = "RANDOMLY_STEPPED")]
    RandomlyStepped,
}

/// Which scheduler the `check` functions run.
///
/// There is a variant for each scheduler in `shuttle-schedulers` that explores schedules on its
/// own. These have none: `ReplayScheduler`, because it needs a schedule (set `trace_file`), and
/// `AnnotationScheduler` and `UncontrolledNondeterminismCheckScheduler`, which wrap another scheduler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SchedulerKind {
    /// Shuttle's default scheduler. The policy designated as default may change in the future
    #[serde(alias = "DEFAULT")]
    Default,
    /// `RandomScheduler`
    #[serde(alias = "RANDOM")]
    Random,
    /// `PctScheduler`
    #[serde(alias = "PCT")]
    Pct,
    /// `DfsScheduler`
    #[serde(alias = "DFS")]
    Dfs,
    /// `RoundRobinScheduler`
    #[serde(alias = "ROUND_ROBIN")]
    RoundRobin,
    /// `UrwRandomScheduler`
    #[serde(alias = "URW")]
    Urw,
    /// A `PortfolioRunner` that runs a `RandomScheduler` and a `PctScheduler`
    #[serde(alias = "PORTFOLIO")]
    Portfolio,
}

/// Prefix for every Shuttle environment variable.
const ENV_PREFIX: &str = "SHUTTLE";

/// Environment variable that names the settings file, in place of the default.
const CONFIG_FILE_ENV: &str = "SHUTTLE_CONFIG_FILE";

/// Settings file that is used when `SHUTTLE_CONFIG_FILE` is not set. It is optional.
const DEFAULT_CONFIG_FILE: &str = "shuttle.toml";

/// The settings file to read, and whether it must exist.
fn config_file() -> (PathBuf, bool) {
    match std::env::var_os(CONFIG_FILE_ENV).filter(|path| !path.is_empty()) {
        Some(path) => (path.into(), true),
        None => (DEFAULT_CONFIG_FILE.into(), false),
    }
}

/// The keys that `source` sets, with its aliases resolved within it, so that a later layer
/// overrides them:
/// - `trace_dir` is `failure_persistence = "file:<dir>"`, unless `failure_persistence` is set too.
/// - `scheduler_args` and `time_model_args` given as comma-separated `key=value` pairs become
///   tables, so that they merge per key with those of other layers, as tables do.
fn layer(source: impl ::config::Source) -> Result<::config::Config, ::config::ConfigError> {
    let keys = source.collect()?;
    let mut layer = ::config::Config::builder();
    for (key, value) in &keys {
        match key.as_str() {
            "trace_dir" => {
                let dir = value.clone().into_string()?;
                if !dir.is_empty() && !keys.contains_key("failure_persistence") {
                    layer = layer.set_override("failure_persistence", format!("file:{dir}"))?;
                }
            }
            "scheduler_args" | "time_model_args" if value.clone().into_table().is_err() => {
                for pair in value
                    .clone()
                    .into_string()?
                    .split(',')
                    .filter(|pair| !pair.trim().is_empty())
                {
                    let (arg, value) = pair.split_once('=').ok_or_else(|| {
                        ::config::ConfigError::Message(format!("argument {pair:?} of `{key}` is not `key=value`"))
                    })?;
                    layer = layer.set_override(format!("{key}.{}", arg.trim()), value.trim())?;
                }
            }
            _ => layer = layer.set_override(key.as_str(), value.clone())?,
        }
    }
    layer.build()
}

/// `max_time` as the `timeout_secs` key: a number of seconds. It is written as a string of the
/// exact seconds and nanoseconds, such as `"1.500000000"`, which reads back as the same `Duration`.
mod seconds {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub(super) fn serialize<S: Serializer>(value: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(duration) => {
                serializer.serialize_some(&format!("{}.{:09}", duration.as_secs(), duration.subsec_nanos()))
            }
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Duration>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Secs {
            Number(f64),
            Text(String),
        }
        let duration = match Option::<Secs>::deserialize(deserializer)? {
            None => return Ok(None),
            Some(Secs::Number(secs)) => Duration::try_from_secs_f64(secs).ok(),
            Some(Secs::Text(text)) => parse(text.trim()),
        };
        duration
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("not a number of seconds"))
    }

    /// `text` as a number of seconds, exactly if it has at most 9 decimals.
    fn parse(text: &str) -> Option<Duration> {
        let (secs, nanos) = text.split_once('.').unwrap_or((text, ""));
        let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
        if digits(secs) && digits(nanos) && nanos.len() <= 9 && !(secs.is_empty() && nanos.is_empty()) {
            let nanos = format!("{nanos:0<9}");
            Some(Duration::new(secs.parse().unwrap_or(0), nanos.parse().ok()?))
        } else {
            Duration::try_from_secs_f64(text.parse().ok()?).ok()
        }
    }
}

/// Deserializes a struct that is `#[serde(flatten)]`ed into another through the `config` crate.
/// Serde reads a flattened struct from values it has buffered, which skips the `config` crate's
/// conversion of strings (which environment variables all are) to numbers and booleans; reading
/// the buffered values into a `config::Value` and the struct from that restores it.
fn via_config<'de, T: serde::de::DeserializeOwned, D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
    ::config::Value::deserialize(deserializer)?
        .try_deserialize()
        .map_err(serde::de::Error::custom)
}

/// `args[key]` parsed as a `T`, or `None` if it isn't set. Panics if it can't be parsed.
fn parse_arg<T: FromStr>(args: &BTreeMap<String, String>, kind: &str, key: &str) -> Option<T> {
    let value = args.get(key)?;
    Some(
        value
            .parse()
            .unwrap_or_else(|_| panic!("invalid {kind} argument `{key}`: {value:?}")),
    )
}

/// `scheduler_args` and `time_model_args`: a table of scalars, kept as strings. (See [`layer`] for
/// the `key=value` form.)
fn scheduler_args<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error> {
    use serde::de::Error;
    ::config::Value::deserialize(deserializer)?
        .into_table()
        .map_err(D::Error::custom)?
        .into_iter()
        .map(|(key, value)| Ok((key, value.into_string().map_err(D::Error::custom)?)))
        .collect()
}
