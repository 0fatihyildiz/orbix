//! `orbix shim install|uninstall|status [--dir DIR] [--json]`: a `tmux` symlink to
//! this binary (`tmux.exe` on Windows), so a shell (and every tool that runs `tmux`)
//! reaches the tmux shim in [`super::tmux`]. The shim writes that one symlink inside
//! `--dir` (default `<config_dir>/bin`) and nothing else; the PATH hint it prints is
//! for the user.

use std::path::{Path, PathBuf};

use serde::Serialize;

const USAGE: &str = "usage: orbix shim install|uninstall|status [--dir DIR] [--json]";
/// The link's file name: `tmux.exe` on Windows, where cmd.exe and PowerShell run
/// only names with a `PATHEXT` extension; `tmux` elsewhere.
#[cfg(windows)]
pub(crate) const SHIM_NAME: &str = "tmux.exe";
#[cfg(not(windows))]
pub(crate) const SHIM_NAME: &str = "tmux";

pub(super) fn run_shim_command(args: &[String]) -> std::io::Result<i32> {
    let Some(action) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    if matches!(action, "help" | "--help" | "-h") && args.len() == 1 {
        eprintln!("{USAGE}");
        eprintln!();
        eprintln!("install   create <dir>/tmux as a symlink to this orbix binary (default dir: <config_dir>/bin)");
        eprintln!("uninstall remove that symlink");
        eprintln!("status    report the symlink and whether it is the tmux a shell runs");
        return Ok(0);
    }
    if !matches!(action, "install" | "uninstall" | "status") {
        eprintln!("{USAGE}");
        return Ok(2);
    }
    let Some(options) = Options::parse(&args[1..]) else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    match action {
        "install" => install(&options),
        "uninstall" => uninstall(&options),
        _ => status(&options),
    }
}

/// The command tree for `orbix --help` and shell completions.
pub(crate) fn spec_command() -> clap::Command {
    fn leaf(name: &'static str, about: &'static str) -> clap::Command {
        clap::Command::new(name)
            .about(about)
            .arg(clap::Arg::new("dir").long("dir").value_name("DIR"))
            .arg(
                clap::Arg::new("json")
                    .long("json")
                    .action(clap::ArgAction::SetTrue),
            )
    }
    clap::Command::new("shim")
        .about("Install, remove, or report the tmux symlink that runs the tmux shim")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(leaf(
            "install",
            "Create <dir>/tmux as a symlink to this orbix binary",
        ))
        .subcommand(leaf("uninstall", "Remove that symlink"))
        .subcommand(leaf(
            "status",
            "Report the symlink and whether tmux on PATH is it",
        ))
}

struct Options {
    dir: PathBuf,
    json: bool,
}

impl Options {
    fn parse(args: &[String]) -> Option<Self> {
        let mut dir = None;
        let mut json = false;
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            match arg.as_str() {
                "--json" if !json => json = true,
                "--dir" => {
                    let value = args.get(index + 1).filter(|value| !value.is_empty())?;
                    if dir.replace(PathBuf::from(value)).is_some() {
                        return None;
                    }
                    index += 1;
                }
                other if other.starts_with("--dir=") && other.len() > 6 => {
                    dir = Some(PathBuf::from(&other[6..]));
                }
                _ => return None,
            }
            index += 1;
        }
        Some(Options {
            dir: dir.unwrap_or_else(default_dir),
            json,
        })
    }
}

/// What the shim knows about one directory.
#[derive(Serialize)]
struct Report {
    installed: bool,
    dir: String,
    link: String,
    /// Where the symlink points when installed; this binary otherwise.
    target: String,
    /// The `tmux` a shell would run first, when PATH has one.
    tmux_on_path: Option<String>,
    /// Whether that `tmux` is this shim.
    shim_on_path: bool,
}

fn report(dir: &Path, exe: &Path) -> std::io::Result<Report> {
    let link = dir.join(SHIM_NAME);
    let state = inspect_link(&link)?;
    let tmux_on_path = tmux_on_path();
    let shim_on_path = tmux_on_path
        .as_deref()
        .is_some_and(|path| same_file(Path::new(path), &link));
    Ok(Report {
        installed: matches!(&state, LinkState::Link(target) if same_file(target, exe)),
        dir: dir.display().to_string(),
        link: link.display().to_string(),
        target: match state {
            LinkState::Link(target) => target.display().to_string(),
            LinkState::Missing | LinkState::Foreign => exe.display().to_string(),
        },
        tmux_on_path: tmux_on_path.map(|path| path.display().to_string()),
        shim_on_path,
    })
}

fn install(options: &Options) -> std::io::Result<i32> {
    let exe = current_exe()?;
    let link = options.dir.join(SHIM_NAME);
    match inspect_link(&link)? {
        LinkState::Link(target) if same_file(&target, &exe) => {}
        LinkState::Link(target) => {
            return refuse(
                options,
                &format!(
                    "{} is a symlink to {}, not this orbix; remove it yourself",
                    link.display(),
                    target.display()
                ),
            );
        }
        LinkState::Foreign => {
            return refuse(
                options,
                &format!(
                    "{} exists and is not a symlink; remove it yourself",
                    link.display()
                ),
            );
        }
        LinkState::Missing => {
            if let Err(error) = std::fs::create_dir_all(&options.dir) {
                return fail(
                    options,
                    "shim_install_failed",
                    &format!("could not create {}: {error}", options.dir.display()),
                );
            }
            if let Err(error) = symlink(&exe, &link) {
                return fail(
                    options,
                    "shim_install_failed",
                    &format!("could not create {}: {error}", link.display()),
                );
            }
        }
    }
    let report = report(&options.dir, &exe)?;
    if options.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("installed {} -> {}", report.link, report.target);
        println!("add it to PATH: export PATH=\"{}:$PATH\"", report.dir);
        println!("{}", path_hint(&report));
    }
    Ok(0)
}

fn uninstall(options: &Options) -> std::io::Result<i32> {
    let exe = current_exe()?;
    let link = options.dir.join(SHIM_NAME);
    match inspect_link(&link)? {
        LinkState::Link(target) if same_file(&target, &exe) => std::fs::remove_file(&link)?,
        LinkState::Link(target) => {
            return refuse(
                options,
                &format!(
                    "{} is a symlink to {}, not this orbix; remove it yourself",
                    link.display(),
                    target.display()
                ),
            );
        }
        LinkState::Foreign => {
            return refuse(
                options,
                &format!(
                    "{} exists and is not a symlink; remove it yourself",
                    link.display()
                ),
            );
        }
        LinkState::Missing => {}
    }
    let report = report(&options.dir, &exe)?;
    if options.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("removed {}", report.link);
    }
    Ok(0)
}

/// Exit 0 when the shim is installed, 1 when it is not, so `orbix shim status` works in a test.
fn status(options: &Options) -> std::io::Result<i32> {
    let report = report(&options.dir, &current_exe()?)?;
    if options.json {
        println!("{}", serde_json::to_string(&report)?);
    } else if report.installed {
        println!("installed {} -> {}", report.link, report.target);
        println!("{}", path_hint(&report));
    } else {
        println!(
            "not installed ({} would link {})",
            report.link, report.target
        );
    }
    Ok(i32::from(!report.installed))
}

fn refuse(options: &Options, message: &str) -> std::io::Result<i32> {
    fail(options, "shim_refused", message)
}

/// Exit 1 with the error envelope every CLI command prints, or the message on stderr.
fn fail(options: &Options, code: &str, message: &str) -> std::io::Result<i32> {
    if options.json {
        println!(
            "{}",
            serde_json::json!({ "error": { "code": code, "message": message } })
        );
    } else {
        eprintln!("orbix shim: {message}");
    }
    Ok(1)
}

fn path_hint(report: &Report) -> String {
    match (&report.tmux_on_path, report.shim_on_path) {
        (Some(path), true) => format!("tmux on PATH resolves to the shim: {path}"),
        (Some(path), false) => format!(
            "tmux on PATH resolves to {path}, not the shim; put {} first",
            report.dir
        ),
        (None, _) => "tmux is not on PATH yet".to_string(),
    }
}

fn default_dir() -> PathBuf {
    crate::config::config_dir().join("bin")
}

fn current_exe() -> std::io::Result<PathBuf> {
    std::env::current_exe()?.canonicalize()
}

/// What is at the shim's path.
enum LinkState {
    Missing,
    /// A file or directory that is not a symlink.
    Foreign,
    /// A symlink, with its resolved target.
    Link(PathBuf),
}

fn inspect_link(path: &Path) -> std::io::Result<LinkState> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LinkState::Missing);
        }
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_symlink() {
        return Ok(LinkState::Foreign);
    }
    let target = std::fs::read_link(path)?;
    Ok(LinkState::Link(
        parent_of(path)
            .join(target)
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf()),
    ))
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The first `tmux` on PATH, as a shell would run it.
fn tmux_on_path() -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(SHIM_NAME))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link).map_err(explain_symlink_error)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link).map_err(explain_symlink_error)
}

/// `symlink_file` on Windows fails with `PermissionDenied` unless the shell is
/// elevated or Developer Mode is on, and the bare OS error does not say so.
fn explain_symlink_error(error: std::io::Error) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        std::io::Error::new(
            error.kind(),
            format!(
                "{error}; creating a symlink needs write access to the directory, and on \
                 Windows Developer Mode (Settings > Privacy & security > For developers) \
                 or an elevated shell"
            ),
        )
    } else {
        error
    }
}

/// Two paths name the same file when both exist and their canonical forms agree.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// True when `argv[0]` names this binary `tmux`: the symlink `orbix shim install` made.
pub(crate) fn invoked_as_tmux(argv0: Option<&str>) -> bool {
    argv0
        .map(Path::new)
        .and_then(Path::file_stem)
        .is_some_and(|stem| stem == SHIM_NAME)
}

/// Rewrites a `tmux` invocation into the `orbix` arguments that run the shim:
/// `tmux -L proj new-session -d` becomes `orbix --session proj tmux new-session -d`,
/// because a tmux socket name (`-L`) is an Orbix session.
pub(crate) fn rewrite_argv0_invocation(args: &mut Vec<String>) {
    if !invoked_as_tmux(args.first().map(String::as_str)) {
        return;
    }
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let mut index = 0;
    let mut session = None;
    while let Some(arg) = rest.get(index) {
        if arg == "-L" {
            session = rest.get(index + 1).cloned();
            index += 2;
        } else if let Some(name) = arg.strip_prefix("-L").filter(|name| !name.is_empty()) {
            session = Some(name.to_owned());
            index += 1;
        } else {
            break;
        }
    }
    let mut rewritten = vec![args[0].clone()];
    if let Some(session) = session {
        rewritten.push("--session".into());
        rewritten.push(session);
    }
    rewritten.push("tmux".into());
    rewritten.extend_from_slice(&rest[index..]);
    *args = rewritten;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn argv0_named_tmux_runs_the_shim_and_maps_the_socket_name_to_a_session() {
        for (argv0, invoked) in [
            ("/usr/local/bin/tmux", true),
            ("tmux", true),
            // The Windows link's name; `/` separates on every platform (`\` only on Windows,
            // where `the_windows_link_is_tmux_exe` covers the real path).
            ("/usr/local/bin/tmux.exe", true),
            ("/usr/local/bin/orbix", false),
            ("/usr/local/bin/tmuxinator", false),
        ] {
            assert_eq!(invoked_as_tmux(Some(argv0)), invoked, "{argv0}");
        }
        let mut plain = args(&["/bin/tmux", "new-session", "-d", "-s", "proj"]);
        rewrite_argv0_invocation(&mut plain);
        assert_eq!(
            plain,
            args(&["/bin/tmux", "tmux", "new-session", "-d", "-s", "proj"])
        );
        let mut socket = args(&["tmux", "-L", "proj", "list-sessions"]);
        rewrite_argv0_invocation(&mut socket);
        assert_eq!(
            socket,
            args(&["tmux", "--session", "proj", "tmux", "list-sessions"])
        );
        let mut attached = args(&["tmux", "-Lproj", "-V"]);
        rewrite_argv0_invocation(&mut attached);
        assert_eq!(attached, args(&["tmux", "--session", "proj", "tmux", "-V"]));
        let mut orbix = args(&["orbix", "tmux", "-L", "proj"]);
        rewrite_argv0_invocation(&mut orbix);
        assert_eq!(
            orbix,
            args(&["orbix", "tmux", "-L", "proj"]),
            "an explicit `orbix tmux` is left alone"
        );
    }

    #[test]
    fn a_refused_symlink_says_what_it_needs() {
        let refused =
            explain_symlink_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        let message = refused.to_string();
        assert!(message.starts_with("permission denied"), "{message}");
        assert!(message.contains("Developer Mode"), "{message}");

        let other = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        assert_eq!(explain_symlink_error(other).to_string(), "gone");
    }

    /// Windows-only: this runs on the Windows CI target, not on the Unix maintainers'
    /// machines, so a Unix test run cannot show it failing.
    #[cfg(windows)]
    #[test]
    fn the_windows_link_is_tmux_exe() {
        assert_eq!(SHIM_NAME, "tmux.exe");
        assert_eq!(
            Path::new(SHIM_NAME)
                .file_stem()
                .and_then(|stem| stem.to_str()),
            Some("tmux")
        );
        assert!(invoked_as_tmux(Some(SHIM_NAME)));
    }

    #[test]
    fn options_take_a_dir_once_and_json() {
        let parsed = Options::parse(&args(&["--dir", "/tmp/x", "--json"])).unwrap();
        assert_eq!(parsed.dir, PathBuf::from("/tmp/x"));
        assert!(parsed.json);
        assert!(Options::parse(&args(&["--dir=/tmp/y"])).is_some());
        for bad in [
            args(&["--dir"]),
            args(&["--dir", ""]),
            args(&["--dir", "a", "--dir", "b"]),
            args(&["--json", "--json"]),
            args(&["--bogus"]),
            args(&["extra"]),
        ] {
            assert!(Options::parse(&bad).is_none(), "{bad:?}");
        }
    }
}
