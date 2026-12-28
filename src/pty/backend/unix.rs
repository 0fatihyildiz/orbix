use std::os::fd::{FromRawFd, OwnedFd};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};

use crate::pty::fd;

pub(crate) struct SpawnedPty {
    pub master_fd: OwnedFd,
    pub child: Box<dyn Child + Send + Sync>,
}

pub(crate) fn spawn_with_portable_pty(
    rows: u16,
    cols: u16,
    cmd: CommandBuilder,
) -> std::io::Result<SpawnedPty> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let master_fd = pair
        .master
        .as_raw_fd()
        .ok_or_else(|| std::io::Error::other("pty master fd is unavailable"))?;
    let actor_fd = fd::duplicate_cloexec_fd(master_fd)?;
    let actor_fd = unsafe { OwnedFd::from_raw_fd(actor_fd) };
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    drop(pair);

    Ok(SpawnedPty {
        master_fd: actor_fd,
        child,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn parent_pty_fd_targets() -> Vec<String> {
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return Vec::new();
        };
        let mut targets: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .map(|target| target.to_string_lossy().into_owned())
            .filter(|target| target.starts_with("/dev/pts/") || target == "/dev/ptmx")
            .collect();
        targets.sort();
        targets
    }

    fn parent_pty_fd_count() -> usize {
        parent_pty_fd_targets().len()
    }

    #[test]
    #[ignore = "spawned in a child process by portable_pty_setup_leaves_one_parent_pty_fd"]
    fn portable_pty_fd_probe_child() {
        let before = parent_pty_fd_count();
        let mut cmd = CommandBuilder::new("/bin/cat");
        cmd.env(crate::ORBIX_ENV_VAR, crate::ORBIX_ENV_VALUE);

        let mut spawned =
            spawn_with_portable_pty(24, 80, cmd).expect("portable-pty setup succeeds");
        let after = parent_pty_fd_targets();
        println!("PTY_FD_PROBE {before} {}", after.len());

        let _ = spawned.child.kill();
        let _ = spawned.child.wait();
        drop(spawned.master_fd);
    }

    /// The count is the whole process's, so it holds only where no other test
    /// is spawning: the probe runs alone in a child copy of this binary.
    #[test]
    fn portable_pty_setup_leaves_one_parent_pty_fd() {
        let output =
            crate::test_child::run_helper("pty::backend::unix::tests::portable_pty_fd_probe_child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        // libtest prints the test's name before the helper's first line.
        let counts = stdout.split("PTY_FD_PROBE ").nth(1).and_then(|verdict| {
            let mut counts = verdict.split_whitespace();
            let before = counts.next()?.parse::<usize>().ok()?;
            let after = counts.next()?.parse::<usize>().ok()?;
            Some((before, after))
        });
        assert!(
            output.status.success() && counts == Some((0, 1)),
            "portable-pty setup should leave only the Orbix-owned master fd in the parent; status: {}; stdout:\n{stdout}",
            output.status
        );
    }
}
