use std::time::Duration;
use tracing::{error, info};

/// Restart the current process by re-executing the binary.
///
/// On Unix, uses `exec()` to replace the current process image (PID stays the same).
/// On other platforms, spawns a new process and exits.
///
/// This is used for account switching so the bot restarts itself without needing
/// an external supervisor (e.g. `while true; do ./bot; done`).
pub fn restart_process() -> ! {
    let exe = std::env::current_exe().expect("Failed to get current executable path");
    let args: Vec<String> = std::env::args().skip(1).collect();
    info!(
        "[Restart] Re-executing {} with args {:?}",
        exe.display(),
        args
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // exec() skips destructors, so write out queued log lines first.
        crate::logging::flush_logs();
        // exec() replaces the current process image — PID stays the same
        let err = std::process::Command::new(&exe).args(&args).exec();
        // exec() only returns on error
        // Logging is already flushed, so report the failure on stderr too.
        eprintln!("[Restart] Failed to exec: {}", err);
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    {
        match std::process::Command::new(&exe).args(&args).spawn() {
            Ok(_) => crate::logging::exit_process(0),
            Err(e) => {
                tracing::error!("[Restart] Failed to spawn new process: {}", e);
                crate::logging::exit_process(1);
            }
        }
    }
}

/// A panic exits the process at the earliest this long after its start, so a
/// panic that comes back after every login can't become a login loop.
pub const PANIC_EXIT_MIN_UPTIME: Duration = Duration::from_secs(10 * 60);

/// Message of a caught panic.
pub fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&'static str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "no message".to_string()
    }
}

/// A task the bot can't work without has panicked: exit, so the service manager
/// starts a clean process (systemd: after 30 s, at most 5 times in 10 minutes).
/// Waits first if the process is younger than [`PANIC_EXIT_MIN_UPTIME`].
pub async fn exit_after_panic(uptime: Duration) -> ! {
    let wait = PANIC_EXIT_MIN_UPTIME.saturating_sub(uptime);
    error!(
        "[Restart] Exiting in {}s after a panic, for a clean start",
        wait.as_secs()
    );
    tokio::time::sleep(wait).await;
    crate::logging::exit_process(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_text_reads_both_payload_kinds() {
        let fixed = std::panic::catch_unwind(|| -> u8 { panic!("fixed") }).unwrap_err();
        assert_eq!(panic_text(&*fixed), "fixed");
        let n = 7;
        let formatted = std::panic::catch_unwind(|| -> u8 { panic!("slot {n}") }).unwrap_err();
        assert_eq!(panic_text(&*formatted), "slot 7");
    }
}
