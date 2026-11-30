/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

//! Getting out, always: a runtime whose shutdown is bounded, and a second
//! interrupt that ends the process at once.
//!
//! Once tokio has installed a signal handler it stays installed for the life
//! of the process, so after the first Ctrl-C the default "terminate" is gone.
//! Every place that turns an interrupt into a graceful leave therefore also
//! waits for a second one and exits with [`INTERRUPTED`].

use std::future::Future;
use std::time::Duration;

/// Exit status after an interrupt (128 + SIGINT, the shell convention).
pub const INTERRUPTED: i32 = 130;

/// How long the runtime may wait for its blocking tasks (a capture device
/// that hangs in `stop`) after the mode returned.
pub const RUNTIME_SHUTDOWN: Duration = Duration::from_secs(2);

/// Runs `main` on a multi-thread runtime and then shuts it down, waiting at
/// most `shutdown` for blocking tasks still running. `#[tokio::main]` would
/// wait for them forever.
pub fn run_bounded<F: Future>(main: F, shutdown: Duration) -> std::io::Result<F::Output> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let output = runtime.block_on(main);
    runtime.shutdown_timeout(shutdown);
    Ok(output)
}

/// The next SIGINT or SIGTERM (Ctrl-C outside unix).
pub async fn interrupted() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut int), Ok(mut term)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Waits for an interrupt and ends the process with [`INTERRUPTED`]. For
/// after the graceful path has started (or the screen is gone): the user
/// asked twice.
pub async fn exit_on_interrupt(what: &str) -> ! {
    interrupted().await;
    eprintln!("interrupted again; exiting without waiting for {what}");
    std::process::exit(INTERRUPTED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A blocking task that never returns (a camera hung in `stop`) does not
    /// keep the process from exiting.
    #[test]
    fn a_hung_blocking_task_does_not_hold_the_exit() {
        let started = Instant::now();
        let output = run_bounded(
            async {
                tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(60)));
                7
            },
            Duration::from_millis(200),
        )
        .expect("runtime");
        assert_eq!(output, 7);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
