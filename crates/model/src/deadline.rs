//! One ORT run-termination helper for every deadline-bound inference (query encoder and
//! passage scorer alike): `RunOptions::terminate` fired by an alarm at the deadline.
use ort::session::RunOptions;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

/// Runs `work` with fresh ORT run options that are terminated once `deadline` passes, or
/// before `work` starts when it already has; an inference run with them then fails
/// instead of running to completion. `None` never terminates. Options are per call, so a
/// termination never reaches a later run.
pub fn run_until<T>(
    deadline: Option<Instant>,
    work: impl FnOnce(&RunOptions) -> T,
) -> Result<T, ort::Error> {
    let options = RunOptions::new()?;
    let Some(deadline) = deadline else {
        return Ok(work(&options));
    };
    if Instant::now() >= deadline {
        options.terminate()?;
        return Ok(work(&options));
    }
    let finished = AtomicBool::new(false);
    Ok(std::thread::scope(|scope| {
        let alarm = scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = options.terminate();
                    break;
                }
                std::thread::park_timeout(remaining);
            }
        });
        let result = work(&options);
        finished.store(true, Ordering::Release);
        alarm.thread().unpark();
        if let Err(panic) = alarm.join() {
            std::panic::resume_unwind(panic);
        }
        result
    }))
}
