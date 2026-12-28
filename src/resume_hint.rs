//! OSC 7577 Program Resume hints (<https://superlogical.com/rex/docs/build/program-resume>).
//!
//! A program reports `ESC ] 7577 ; <body> ST` where `body` is `key=value` pairs joined by
//! `:` and ending in `mac`: the SHA-256 of the preceding body text, a `:`, and the per-pane
//! token `OSC7577_TOKEN`. Only a process that inherited the token can produce a valid `mac`,
//! so displayed text and remote output cannot register a resume command. Orbix stores the
//! last accepted report per pane and re-queues it on `pane resume`; nothing here runs a
//! program by itself.

use std::path::Path;
use std::time::{Instant, SystemTime};

use base64::Engine as _;
use sha2::{Digest, Sha256};

/// Environment variable Orbix sets for the first process of every pane it spawns.
pub(crate) const TOKEN_ENV_VAR: &str = "OSC7577_TOKEN";
/// How long after receipt a hint may still be resumed.
pub const HINT_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// Reports whose `time` is further than this from the clock are ignored.
pub const TIME_WINDOW_SECS: u64 = 60;
/// The spec's minimum; larger reports are rejected after verification.
const MAX_ARGV_ELEMENTS: usize = 64;
const TOKEN_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
const TOKEN_LEN: usize = 32;
const LOCK_FILE: &str = ".resume-trust.lock";

/// One report as it arrived, before the `mac` and `time` are checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumeReport {
    pub pid: u32,
    pub time: u64,
    pub command: ResumeCommand,
    /// The body exactly as sent, without the final `:mac=...`, which the `mac` covers.
    pub signed_body: String,
    pub mac: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeCommand {
    Argv(Vec<String>),
    /// Well-formed but not usable (too many elements, a relative program, both `argv` and
    /// `clear`): the spec says such a report replaces the owner's earlier record.
    Rejected,
    Clear,
}

/// The last accepted report of a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumeHint {
    pub argv: Vec<String>,
    pub pid: u32,
    /// The report's `time`, in seconds since the epoch.
    pub time: u64,
    pub received_at: Instant,
    pub received_at_ms: u64,
}

impl ResumeHint {
    pub(crate) fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.received_at).as_secs() >= HINT_TTL_SECS
    }

    /// The program a report names, which is what the trust rule looks at.
    pub(crate) fn program(&self) -> &str {
        self.argv.first().map(String::as_str).unwrap_or_default()
    }
}

/// What an accepted report does to the stored hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeUpdate {
    Set(ResumeHint),
    Clear,
}

fn is_value_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

fn is_digits(value: &str) -> bool {
    matches!(value.as_bytes().first(), Some(b'1'..=b'9'))
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_absolute_path(text: &str) -> bool {
    let path = Path::new(text);
    if path.is_absolute() {
        return true;
    }
    // Windows: `C:\x`, `C:/x`, and `\\server\share\x` are absolute on every host.
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        || text.starts_with(r"\\")
}

fn is_bare_command(text: &str) -> bool {
    let bytes = text.as_bytes();
    let windows_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    !text.is_empty() && !text.starts_with('-') && !text.contains(['/', '\\']) && !windows_drive
}

fn decode_element(element: &str) -> Option<String> {
    if element.is_empty() {
        return Some(String::new());
    }
    if !element
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'=')
    {
        return None;
    }
    let padded = element.len() % 4;
    match padded {
        0 => {}
        2 | 3 => {}
        _ => return None,
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(element)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    text.chars().all(|ch| !ch.is_control()).then_some(text)
}

/// Strict structural parse, as the spec requires: any malformed pair, repeated key, value
/// that does not fit its key, or undecodable base64 ignores the whole report.
pub(crate) fn parse_report(payload: &[u8]) -> Option<ResumeReport> {
    let body = std::str::from_utf8(payload).ok()?;
    if body == "?" {
        return None;
    }
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for pair in body.split(':') {
        let (key, value) = pair.split_once('=')?;
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_lowercase()) {
            return None;
        }
        if !value.bytes().all(is_value_char) {
            return None;
        }
        if pairs.iter().any(|(seen, _)| *seen == key) {
            return None;
        }
        pairs.push((key, value));
    }
    let (mac_key, mac) = *pairs.last()?;
    if mac_key != "mac"
        || mac.len() != 64
        || !mac
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return None;
    }
    let value_of = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    };
    let pid = value_of("pid").filter(|pid| is_digits(pid))?;
    let time = value_of("time").filter(|time| is_digits(time))?;
    let pid: u32 = pid.parse().ok()?;
    let time: u64 = time.parse().ok()?;
    if let Some(need) = value_of("need") {
        // Orbix implements no optional keys, so a report that needs one is rejected.
        if !need.is_empty() {
            return None;
        }
    }
    let argv = value_of("argv");
    let clear = value_of("clear");
    let command = match (argv, clear) {
        (Some(argv), None) if !argv.is_empty() => {
            let elements: Vec<&str> = argv.split(',').collect();
            let mut decoded = Vec::with_capacity(elements.len());
            let usable = elements.len() <= MAX_ARGV_ELEMENTS;
            for element in elements {
                decoded.push(decode_element(element)?);
            }
            let program_ok = decoded
                .first()
                .is_some_and(|program| is_bare_command(program) || is_absolute_path(program));
            let cwd_ok = match value_of("cwd") {
                Some(cwd) if !cwd.is_empty() => is_absolute_path(&decode_element(cwd)?),
                Some(_) => false,
                None => true,
            };
            if usable && program_ok && cwd_ok {
                ResumeCommand::Argv(decoded)
            } else {
                ResumeCommand::Rejected
            }
        }
        (None, Some("1")) => ResumeCommand::Clear,
        (None, Some(_)) | (None, None) => return None,
        // `argv` and `clear` together, or an empty `argv=` value, are rejected after the
        // `mac` and `time` checks, which drops the owner's earlier record.
        _ => ResumeCommand::Rejected,
    };
    let signed_body = body.strip_suffix(&format!(":mac={mac}"))?;
    Some(ResumeReport {
        pid,
        time,
        command,
        signed_body: signed_body.to_string(),
        mac: mac.to_string(),
    })
}

/// The report's `mac` recomputed with `token`.
pub(crate) fn verify(report: &ResumeReport, token: &str) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(report.signed_body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    hasher.finalize()[..]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == report.mac
}

/// Decides what a report does to `current`. Reports that fail the `mac` or `time` check
/// are ignored completely; anything else replaces the record of the same owner.
pub(crate) fn accept(
    report: ResumeReport,
    token: Option<&str>,
    now: SystemTime,
    current: Option<&ResumeHint>,
) -> Option<ResumeUpdate> {
    let token = token?;
    if !verify(&report, token) {
        return None;
    }
    let now_secs = now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
    if report.time.abs_diff(now_secs) > TIME_WINDOW_SECS {
        return None;
    }
    if current.is_some_and(|hint| hint.pid == report.pid && report.time < hint.time) {
        return None;
    }
    let same_owner = current.is_none_or(|hint| hint.pid == report.pid);
    match report.command {
        ResumeCommand::Argv(argv) => Some(ResumeUpdate::Set(ResumeHint {
            argv,
            pid: report.pid,
            time: report.time,
            received_at: Instant::now(),
            received_at_ms: unix_ms(now),
        })),
        ResumeCommand::Clear | ResumeCommand::Rejected if same_owner => Some(ResumeUpdate::Clear),
        ResumeCommand::Clear | ResumeCommand::Rejected => None,
    }
}

/// Set to opt in to OSC 7577 while Orbix runs with elevated rights, which the spec says
/// should not accept reports without an explicit opt-in.
pub(crate) const ALLOW_ELEVATED_ENV_VAR: &str = "ORBIX_OSC7577_ALLOW_ELEVATED";

/// A fresh per-pane token: `TOKEN_LEN` characters of `[A-Za-z0-9_-]` from the operating
/// system's random source. `None` when Orbix runs elevated without the opt-in, or when no
/// randomness is available.
pub(crate) fn generate_token() -> Option<String> {
    if crate::platform::running_elevated() && std::env::var_os(ALLOW_ELEVATED_ENV_VAR).is_none() {
        return None;
    }
    let mut bytes = [0_u8; TOKEN_LEN];
    crate::platform::random_bytes(&mut bytes).ok()?;
    Some(
        bytes
            .iter()
            .map(|byte| TOKEN_CHARS[*byte as usize % TOKEN_CHARS.len()] as char)
            .collect(),
    )
}

/// Trusted program identities per worktree, in `<state_dir>/resume-trust.json` (0600).
pub(crate) fn trust_store_path() -> std::path::PathBuf {
    crate::config::state_dir().join("resume-trust.json")
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct TrustStore {
    #[serde(default)]
    worktrees: std::collections::BTreeMap<String, Vec<String>>,
}

/// The key a pane's working directory is trusted under: its git checkout, else the directory.
pub(crate) fn worktree_key(cwd: &Path) -> String {
    crate::workspace::git_space_metadata(cwd)
        .map(|space| space.repo_root)
        .unwrap_or_else(|| cwd.to_path_buf())
        .display()
        .to_string()
}

pub(crate) fn is_trusted(path: &Path, key: &str, program: &str) -> bool {
    load_trust(path)
        .worktrees
        .get(key)
        .is_some_and(|programs| programs.iter().any(|trusted| trusted == program))
}

/// Remembers `program` as trusted for the worktree `key`.
pub(crate) fn trust_program(path: &Path, key: &str, program: &str) -> std::io::Result<()> {
    let lock_path = path.with_file_name(LOCK_FILE);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock.lock()?;
    let mut store = load_trust(path);
    let programs = store.worktrees.entry(key.to_string()).or_default();
    if !programs.iter().any(|trusted| trusted == program) {
        programs.push(program.to_string());
        programs.sort();
    }
    let temporary = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut file = crate::platform::create_private_state_file(&temporary)?;
    std::io::Write::write_all(&mut file, serde_json::to_string_pretty(&store)?.as_bytes())?;
    file.sync_all()?;
    drop(file);
    if let Err(err) = crate::platform::replace_file(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

fn load_trust(path: &Path) -> TrustStore {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";

    fn mac_for(body: &str, token: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(body.as_bytes());
        hasher.update(b":");
        hasher.update(token.as_bytes());
        hasher.finalize()[..]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn report(body: &str) -> String {
        format!("{body}:mac={}", mac_for(body, TOKEN))
    }

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_795_543_200)
    }

    #[test]
    fn spec_examples_parse_and_verify() {
        // Neovim example from the spec, with its published mac.
        let nvim = "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
        let parsed = parse_report(nvim.as_bytes()).unwrap();
        assert_eq!(
            parsed.command,
            ResumeCommand::Argv(vec![
                "nvim".into(),
                "-S".into(),
                "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into()
            ])
        );
        assert_eq!((parsed.pid, parsed.time), (74877, 1_795_543_200));
        assert!(verify(&parsed, TOKEN), "the spec's mac matches its token");
        assert!(!verify(&parsed, "other-token"));

        let lazygit = "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
        let parsed = parse_report(lazygit.as_bytes()).unwrap();
        assert_eq!(parsed.command, ResumeCommand::Argv(vec!["lazygit".into()]));
        assert!(verify(&parsed, TOKEN));

        let clear = "pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";
        assert_eq!(
            parse_report(clear.as_bytes()).unwrap().command,
            ResumeCommand::Clear
        );
        assert!(verify(&parse_report(clear.as_bytes()).unwrap(), TOKEN));
    }

    #[test]
    fn malformed_reports_are_ignored() {
        let t = "1795543200";
        for body in [
            // no mac
            format!("pid=74877:time={t}:argv=bnZpbQ=="),
            // mac not last
            format!(
                "mac={}:pid=74877:time={t}:argv=bnZpbQ==",
                mac_for(&format!("pid=74877:time={t}:argv=bnZpbQ=="), TOKEN)
            ),
            // no time
            format!(
                "pid=74877:argv=bnZpbQ==:mac={}",
                mac_for("pid=74877:argv=bnZpbQ==", TOKEN)
            ),
            // repeated key
            report(&format!("pid=74877:pid=74877:time={t}:argv=bnZpbQ==")),
            // malformed pair
            report("pid=74877:time:argv=bnZpbQ=="),
            // undecodable base64
            report(&format!("pid=74877:time={t}:argv=!")),
            // base64 length that no padding rule allows
            report(&format!("pid=74877:time={t}:argv=bnZpb")),
            // control character in an argument
            report(&format!("pid=74877:time={t}:argv=bnZpbQ==,Cg==")),
            // clear with another value
            report(&format!("pid=74877:time={t}:clear=2")),
            // unknown key the terminal must implement
            report(&format!("pid=74877:time={t}:argv=bnZpbQ==:need=later")),
            // pid zero
            report(&format!("pid=0:time={t}:argv=bnZpbQ==")),
            // uppercase mac
            format!(
                "pid=74877:time={t}:argv=bnZpbQ==:mac={}",
                mac_for(&format!("pid=74877:time={t}:argv=bnZpbQ=="), TOKEN).to_uppercase()
            ),
        ] {
            assert!(parse_report(body.as_bytes()).is_none(), "{body}");
        }
    }

    #[test]
    fn accepted_reports_replace_the_owner_record_and_others_are_ignored() {
        let t = "1795543200";
        let argv = report(&format!("pid=74877:time={t}:argv=bnZpbQ=="));
        let parsed = parse_report(argv.as_bytes()).unwrap();
        let update = accept(parsed.clone(), Some(TOKEN), now(), None).unwrap();
        let ResumeUpdate::Set(hint) = update else {
            panic!("a valid report stores a hint");
        };
        assert_eq!(hint.argv, ["nvim"]);
        assert_eq!(hint.argv[0], "nvim");

        // Bad mac: ignored, and the existing hint survives untouched.
        let bad = format!(
            "pid=74877:time={t}:argv=bGF6eWdpdA==:mac={}",
            "0".repeat(64)
        );
        assert!(accept(
            parse_report(bad.as_bytes()).unwrap(),
            Some(TOKEN),
            now(),
            Some(&hint)
        )
        .is_none());
        // Wrong token: ignored.
        assert!(accept(parsed.clone(), Some("another-token"), now(), Some(&hint)).is_none());
        // No token (elevated or handoff runtime): ignored.
        assert!(accept(parsed, None, now(), Some(&hint)).is_none());
        // Time too far from the clock: ignored.
        let old =
            parse_report(report("pid=74877:time=1000000000:argv=bGF6eWdpdA==").as_bytes()).unwrap();
        assert!(accept(old, Some(TOKEN), now(), Some(&hint)).is_none());
        // Older than the last accepted report for the same pid: ignored.
        let older =
            parse_report(report("pid=74877:time=1795543199:argv=bGF6eWdpdA==").as_bytes()).unwrap();
        assert!(accept(older, Some(TOKEN), now(), Some(&hint)).is_none());
        // Relative program: rejected after verification, which drops the owner's record.
        let relative =
            parse_report(report(&format!("pid=74877:time={t}:argv=Li9ydW4uc2g=")).as_bytes())
                .unwrap();
        assert_eq!(relative.command, ResumeCommand::Rejected);
        assert_eq!(
            accept(relative, Some(TOKEN), now(), Some(&hint)),
            Some(ResumeUpdate::Clear)
        );
        // clear drops the record of its owner only.
        let clear =
            parse_report(report(&format!("pid=74877:time={t}:clear=1")).as_bytes()).unwrap();
        assert_eq!(
            accept(clear, Some(TOKEN), now(), Some(&hint)),
            Some(ResumeUpdate::Clear)
        );
        let other_clear =
            parse_report(report(&format!("pid=99999:time={t}:clear=1")).as_bytes()).unwrap();
        assert_eq!(accept(other_clear, Some(TOKEN), now(), Some(&hint)), None);
        // An empty argument is allowed anywhere but first.
        let empty_arg =
            parse_report(report(&format!("pid=74877:time={t}:argv=bnZpbQ==,,LVM=")).as_bytes())
                .unwrap();
        assert_eq!(
            empty_arg.command,
            ResumeCommand::Argv(vec!["nvim".into(), String::new(), "-S".into()])
        );
    }

    #[test]
    fn hints_expire_after_the_ttl() {
        let hint = ResumeHint {
            argv: vec!["nvim".into()],
            pid: 1,
            time: 1,
            received_at: Instant::now(),
            received_at_ms: 0,
        };
        assert!(!hint.expired(Instant::now()));
        assert!(hint.expired(Instant::now() + std::time::Duration::from_secs(HINT_TTL_SECS)));
    }

    #[test]
    fn trust_store_round_trips_per_worktree() {
        let base = std::env::temp_dir().join(format!(
            "orbix-wt-test-resume-trust-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("state").join("resume-trust.json");
        assert!(!is_trusted(&path, "/repo", "mytool"));
        trust_program(&path, "/repo", "mytool").unwrap();
        trust_program(&path, "/repo", "mytool").unwrap();
        trust_program(&path, "/repo/wt", "other").unwrap();
        assert!(is_trusted(&path, "/repo", "mytool"));
        assert!(
            !is_trusted(&path, "/repo", "other"),
            "trust is per worktree"
        );
        assert!(!is_trusted(&path, "/repo/wt", "mytool"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::write(&path, "garbage").unwrap();
        assert!(
            !is_trusted(&path, "/repo", "mytool"),
            "a corrupt store trusts nothing"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tokens_have_the_spec_shape_and_differ_per_pane() {
        // Elevated without the opt-in there is no token, which refuses every report.
        let Some(first) = generate_token() else {
            assert!(crate::platform::running_elevated());
            return;
        };
        let second = generate_token().expect("a token when the first one existed");
        for token in [&first, &second] {
            assert!(
                (22..=64).contains(&token.len()) && token.bytes().all(|b| TOKEN_CHARS.contains(&b))
            );
        }
        assert_ne!(first, second, "panes never share a token");
    }
}
