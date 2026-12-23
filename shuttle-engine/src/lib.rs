#![deny(warnings, missing_debug_implementations)]
#![allow(dead_code, clippy::new_without_default)]

pub mod annotations;
pub mod config;
pub mod current;
pub mod future;
pub mod hint;
pub mod runtime;
pub mod scheduler;
pub mod sync_types;
pub mod thread_support;
pub mod time;

pub use config::{
    config, Config, ContinuationFunctionBehavior, FailurePersistence, MaxSteps, SchedulerKind, ShuttleConfig,
    TimeModelKind, UngracefulShutdownConfig, UNGRACEFUL_SHUTDOWN_CONFIG,
};
pub use runtime::runner::{PortfolioRunner, Runner};
pub use sync_types::{ResourceSignature, ResourceType};

/// If this environment variable is set, then Shuttle will capture the backtrace of each task and display
/// the backtraces in the panic message.
/// Capturing backtraces is quite expensive, so this should only be set when debugging a failing test.
pub const CAPTURE_BACKTRACE: &str = "SHUTTLE_CAPTURE_BACKTRACE";

/// The random seed used to initialize either the `RandomScheduler` or `PctScheduler`
/// (both in the `shuttle-schedulers` crate)
const RANDOM_SEED: &str = "SHUTTLE_RANDOM_SEED";

/// If this is set, then warnings about Shuttle's modelling of weak memory and differences between Shuttle's
/// version of LazyStatic and the regular version of LazyStatic will not be emitted.
pub const SILENCE_WARNINGS: &str = "SHUTTLE_SILENCE_WARNINGS";

/// Used in the annotation scheduler to specify where to write the annotations.
pub const ANNOTATION_FILE: &str = "SHUTTLE_ANNOTATION_FILE";

/// Where an `AnnotationScheduler` writes its output: `SHUTTLE_ANNOTATION_FILE`, read again on each
/// call, then `config().annotation_file`, then `annotated.json`.
#[cfg(feature = "annotation")]
pub fn annotation_file() -> String {
    // This variable is read again, unlike the rest of the configuration, because the annotation tests point it
    // at a new temp file for each test while running. An empty value counts as unset.
    std::env::var(ANNOTATION_FILE)
        .ok()
        .filter(|path| !path.is_empty())
        .or_else(|| {
            let path = config::config().annotation_file.as_ref()?;
            Some(path.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "annotated.json".to_string())
}

pub fn silence_warnings() -> bool {
    config::config().runner.silence_warnings
}

pub fn backtrace_enabled() -> bool {
    // Cached by `config()`. This is called on every block and every `Poll::Pending`, so it must
    // not read the environment each time (that showed up as 7-9% of self time when profiled).
    config::config().capture_backtrace
}

pub fn seed_from_env(fallback_seed: u64) -> u64 {
    match config::config().random_seed {
        Some(seed) => {
            tracing::info!(
                "Initializing scheduler with the seed provided by {}: {}",
                RANDOM_SEED,
                seed
            );
            seed
        }
        None => fallback_seed,
    }
}
