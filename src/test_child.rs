//! Runs one `#[ignore]`d helper test of this test binary alone in a child
//! process, for measurements that only hold in a process no other test shares:
//! file descriptors, signal dispositions, and the like. Helpers print a verdict
//! line the spawning test reads back.

#[cfg(unix)]
use std::process::Output;

/// Runs `name`, an `#[ignore]`d test of this binary, alone in a fresh copy of
/// the test binary with its output uncollected, so the helper can report.
#[cfg(unix)]
pub(crate) fn run_helper(name: &str) -> Output {
    let exe = std::env::current_exe().expect("the test binary path");
    std::process::Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            name,
            "--nocapture",
            "--test-threads=1",
        ])
        .env("ORBIX_TEST_CHILD", "1")
        .output()
        .expect("spawn the helper test")
}
