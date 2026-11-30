//! The bar's helper processes live no longer than the bar.

use std::io;

/// Make a helper the bar owns receive `SIGTERM` when the bar dies, however it
/// dies.
///
/// `kill_on_drop` only covers an orderly shutdown that drops the `Child`. A
/// bar that is killed, aborts on a panic, or exits without unwinding runs no
/// destructors, and a helper waiting on anything but its stdin would be
/// orphaned.
///
/// The kernel sends the signal when the *thread* that spawned the child exits,
/// so spawn only from async code on the runtime's worker threads, which live as
/// long as the bar. A `spawn_blocking` thread exits after idling and would take
/// the helper with it.
pub fn die_with_bar(command: &mut tokio::process::Command) -> &mut tokio::process::Command {
    // SAFETY: `getpid` is async-signal-safe; this runs before the fork.
    let bar = unsafe { libc::getpid() };
    // SAFETY: the hook only makes async-signal-safe calls (`prctl`, `getppid`)
    // and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            // The bar died between fork and prctl, so the signal will never
            // come: don't start a helper nobody owns.
            if libc::getppid() != bar {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// The kernel ties the signal to the spawning thread, so a thread that
    /// spawns a helper and exits stands in for the bar dying.
    #[test]
    fn helper_is_terminated_when_its_spawner_dies() {
        let pid = std::thread::spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut command = tokio::process::Command::new("sleep");
                    command.arg("60").stdin(Stdio::null());
                    let child = die_with_bar(&mut command).spawn().unwrap();
                    let pid = child.id().unwrap() as libc::pid_t;
                    // Not dropped: the test reaps it, not tokio.
                    std::mem::forget(child);
                    pid
                })
        })
        .join()
        .unwrap();

        let mut status = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: waiting on this process's own child; `status` is a valid out-param.
        while unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
            assert!(Instant::now() < deadline, "helper outlived its spawner");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
    }
}
