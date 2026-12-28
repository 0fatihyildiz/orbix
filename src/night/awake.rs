//! Keeps the machine from sleeping while a night runs: `caffeinate` on macOS,
//! `systemd-inhibit` on Linux, and `SetThreadExecutionState` on Windows. All
//! of it is let go when the `Awake` value is dropped (the night ended or
//! Ctrl-C) and, for the helper programs, when this process disappears. Where
//! the platform has no way to, or the tool is missing, nothing happens.

use std::process::{Child, Command, Stdio};

use super::agents::which;

pub(crate) struct Awake {
    helper: Option<Child>,
    // kept for its Drop, which gives the requirement back
    #[cfg(windows)]
    #[allow(dead_code)]
    hold: Option<Hold>,
}

impl Awake {
    /// Asks the system not to sleep. Quietly does nothing when it cannot.
    pub(crate) fn new() -> Awake {
        let helper = helper_command(std::process::id()).and_then(|mut cmd| {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        });
        Awake {
            helper,
            #[cfg(windows)]
            hold: Hold::new(),
        }
    }

    /// True when the system was told to stay awake.
    #[cfg(test)]
    pub(crate) fn holding(&self) -> bool {
        self.helper.is_some()
    }
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(mut child) = self.helper.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn helper_command(pid: u32) -> Option<Command> {
    if cfg!(target_os = "macos") && which("caffeinate").is_some() {
        let mut cmd = Command::new("caffeinate");
        cmd.args(["-i", "-w", &pid.to_string()]);
        return Some(cmd);
    }
    if cfg!(target_os = "linux") && which("systemd-inhibit").is_some() {
        return Some(inhibit_command(pid));
    }
    None
}

/// `systemd-inhibit` holds its lock for as long as the command it runs; that
/// command waits for `pid` to exit.
fn inhibit_command(pid: u32) -> Command {
    let mut cmd = Command::new("systemd-inhibit");
    cmd.args([
        "--what=idle:sleep",
        "--who=orbix",
        "--why=running tonight's tasks",
        "--mode=block",
        "sh",
        "-c",
        r#"while kill -0 "$1" 2>/dev/null; do sleep 5; done"#,
        "sh",
        &pid.to_string(),
    ]);
    cmd
}

#[cfg(windows)]
mod windows {
    use std::sync::mpsc::{self, Sender};
    use std::thread::JoinHandle;

    use windows_sys::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };

    const KEEP: u32 = ES_CONTINUOUS | ES_SYSTEM_REQUIRED;

    /// The requirement belongs to the thread that made it, so a thread of its
    /// own holds it until told to stop.
    pub(crate) struct Hold {
        stop: Option<Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Hold {
        pub(crate) fn new() -> Option<Hold> {
            let (stop, stopped) = mpsc::channel::<()>();
            let (seen_tx, seen_rx) = mpsc::channel::<u32>();
            let thread = std::thread::spawn(move || {
                // SAFETY: SetThreadExecutionState takes only flags and changes only this
                // thread's own state.
                unsafe {
                    if SetThreadExecutionState(KEEP) == 0 {
                        let _ = seen_tx.send(0);
                        return;
                    }
                    // Asking again with the same flags returns the state that is held right now.
                    let _ = seen_tx.send(SetThreadExecutionState(KEEP));
                    let _ = stopped.recv(); // returns when the sender is dropped
                    SetThreadExecutionState(ES_CONTINUOUS);
                }
            });
            let seen = seen_rx.recv().unwrap_or(0);
            let mut hold = Hold {
                stop: Some(stop),
                thread: Some(thread),
            };
            if seen & ES_SYSTEM_REQUIRED == 0 {
                hold.release();
                return None;
            }
            Some(hold)
        }

        fn release(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            self.release();
        }
    }
}

#[cfg(windows)]
use windows::Hold;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_inhibit_command_waits_for_this_process() {
        let cmd = inhibit_command(std::process::id());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "--what=idle:sleep");
        assert_eq!(args[args.len() - 1], std::process::id().to_string());
        assert!(args.contains(&"--mode=block".to_string()));
        // The helper's shell loop is the one that waits; it is valid shell.
        let out = std::process::Command::new("sh")
            .args(["-n", "-c", &args[args.len() - 3]])
            .status()
            .unwrap();
        assert!(out.success());
    }

    #[test]
    fn awake_runs_without_a_helper_and_releases_quietly() {
        let awake = Awake::new();
        // Whether the platform could help or not, dropping is quiet and idempotent.
        drop(awake);
        let awake = Awake::default();
        assert_eq!(awake.holding(), awake.helper.is_some());
    }
}
