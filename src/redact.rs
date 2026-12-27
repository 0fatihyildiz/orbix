//! Secret redaction shared by night mode and the audit journal. Everything that
//! goes into a prompt, the ideas list, the queue, or the morning report passes
//! through `redact` first: keys, tokens, passwords, and email addresses become
//! `[redacted]`, while paths, versions, and ordinary words stay readable. The
//! journal additionally summarizes free text with [`free_text_summary`] and
//! walks request parameters with [`redact_value`].

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};

static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Not after a letter or digit (`risk-`, `desk-`); the character before is kept
        // through `${1}` below, since the regex crate has no lookbehind.
        r"(^|[^A-Za-z0-9])sk-[A-Za-z0-9_\-]{16,}",
        r"(?:ghp|gho|ghu|ghs|github_pat)_[A-Za-z0-9_]{20,}",
        r"xox[abprs]-[A-Za-z0-9\-]{10,}",
        // AWS access keys: long-term (AKIA) and temporary STS (ASIA).
        r"A(?:KI|SI)A[0-9A-Z]{16}",
        // Stripe secret and restricted keys, GitLab personal access tokens, Hugging Face tokens.
        r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}",
        r"glpat-[A-Za-z0-9_\-]{20,}",
        r"hf_[A-Za-z0-9]{30,}",
        r"AIza[0-9A-Za-z_\-]{30,}",
        r"(?i)bearer\s+[A-Za-z0-9._\-]{16,}",
        // A secret after its key name: `password: ...`, `SECRET_KEY=...`, and in JSON or
        // a dict, `"password": "..."`. A quoted value is hidden up to its closing quote,
        // spaces and escaped quotes like `\"` included. A sentence like `Forgot password: add a
        // reset link` is kept: see `starts_a_sentence`.
        r#"(?i)((?:^|[^A-Za-z0-9_])["']?)(?:password|passwd|passphrase|secret[_-]?key|private[_-]?key|secret|token|api[_-]?key)["']?\s*[:=]\s*(?:"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|\S+)"#,
        // `pwd` and `pass` are short, so they count only as a whole name or after `_` or `-`
        // (`MYSQL_PWD`, `DB_PASS`), not inside `bypass` or `compass`.
        r#"(?i)((?:^|[^A-Za-z0-9_\-])-{0,2})["']?(?:[A-Za-z0-9]+[_-])*(?:pwd|pass)["']?\s*[:=]\s*(?:"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|\S+)"#,
    ]
    .iter()
    .filter_map(|p| Regex::new(p).ok())
    .collect()
});

// A long run of key-like characters is a token only with a digit in it:
// `src/components/dashboard/RevenueChartWidget.tsx` and long kebab-case
// names are words, while keys, base64 and commit hashes carry digits.
static LONG: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/=_\-]{40,}").ok());
// The password in a URL, `scheme://user:password@host`: the rest of the URL stays, so
// `postgres://app:hunter2@localhost:5432/app` still says which database it is.
static URL_PASSWORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\b([a-z][a-z0-9+.\-]*://[^\s:/@?#]*:)[^\s/?#]*@").ok());
// The value of `Authorization: Basic ...` is base64 of `user:password`.
static BASIC_AUTH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(authorization:\s*basic\s+)[A-Za-z0-9+/=._\-]+").ok());
// An email address.
static EMAIL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)*\.[A-Za-z]{2,}").ok());
// `wg-quick@wg0.service` is a systemd template unit, not an address.
static UNIT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\.(?:service|socket|timer|mount|path)$").ok());
// `logo@2x.png` is an image at twice the size, not an address.
static SCALE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)@[0-9]+(?:\.[0-9]+)?x\.(?:png|jpe?g|webp|gif|svg|avif|heic|ico|bmp|tiff?)$")
        .ok()
});

pub(crate) const REDACTED: &str = "[redacted]";

/// Longest free-text preview kept anywhere, in characters.
const FREE_TEXT_PREVIEW_CHARS: usize = 120;

/// A prompt, message, or command body is never stored whole: only a redacted
/// preview, its byte length, and a digest that lets two records be compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FreeTextSummary {
    pub redacted_preview: String,
    /// Length of the original text in bytes.
    pub length: usize,
    pub sha256: String,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn free_text_summary(text: &str) -> FreeTextSummary {
    let preview: String = text.chars().take(FREE_TEXT_PREVIEW_CHARS).collect();
    FreeTextSummary {
        redacted_preview: redact(&preview),
        length: text.len(),
        sha256: sha256_hex(text.as_bytes()),
    }
}

/// Fields whose value is prose or a command typed into a terminal: prompts,
/// messages, tasks, and anything a user or agent wrote.
pub(crate) fn is_free_text_key(key: &str) -> bool {
    matches!(
        key,
        "text" | "message" | "body" | "prompt" | "command" | "task" | "query" | "title"
    )
}

/// Fields that name a secret by their key, whatever the value looks like.
pub(crate) fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "passphrase",
        "credential",
        "apikey",
        "api_key",
        "private_key",
        "authorization",
    ]
    .iter()
    .any(|needle| key.contains(needle))
        || key.ends_with("_key")
}

/// A string parameter value as the journal may store it: free text and long
/// values become a summary, a secret-named field is hidden, and anything else is
/// pattern-redacted in place.
pub(crate) fn redact_string(key: &str, value: &str) -> serde_json::Value {
    if is_free_text_key(key) || value.chars().count() > FREE_TEXT_PREVIEW_CHARS {
        serde_json::to_value(free_text_summary(value)).unwrap_or(serde_json::Value::Null)
    } else if is_secret_key(key) {
        serde_json::Value::String(REDACTED.to_string())
    } else {
        serde_json::Value::String(redact(value))
    }
}

/// `value` with every string under it redacted by its key, recursively.
pub(crate) fn redact_value(key: &str, value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => redact_string(key, text),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|item| redact_value(key, item)).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(name, item)| (name.clone(), redact_value(name, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `text` with keys, tokens, passwords, and email addresses replaced by `[redacted]`.
pub(crate) fn redact(text: &str) -> String {
    let mut out = Cow::Borrowed(text);
    if let Some(re) = URL_PASSWORD.as_ref() {
        out = Cow::Owned(re.replace_all(text, "${1}[redacted]@").into_owned());
    }
    if let Some(re) = BASIC_AUTH.as_ref() {
        out = Cow::Owned(re.replace_all(&out, "${1}[redacted]").into_owned());
    }
    for re in PATTERNS.iter() {
        let before = out.to_string();
        out = Cow::Owned(
            re.replace_all(&before, |c: &regex::Captures| {
                let all = c.get(0).map_or("", |m| m.as_str());
                let end = c.get(0).map_or(0, |m| m.end());
                if starts_a_sentence(all, &before[end..]) {
                    all.to_string()
                } else {
                    // Only the `sk-`, key-name and `pwd`/`pass` patterns have a group, holding
                    // the character before the match; for the others it is empty.
                    format!("{}[redacted]", c.get(1).map_or("", |m| m.as_str()))
                }
            })
            .into_owned(),
        );
    }
    if let Some(email) = EMAIL.as_ref() {
        let before = out.to_string();
        out = Cow::Owned(
            email
                .replace_all(&before, |c: &regex::Captures| {
                    let start = c.get(0).map_or(0, |m| m.start());
                    // `git@github.com` in `ssh://git@github.com/acme/web` is the user of a URL
                    // with no password, not an address. A symbol joins the local part only when
                    // an address character comes before it, so `'git@github.com:acme/site.git'`
                    // stays a remote.
                    let local =
                        |ch: char| ch.is_alphanumeric() || "!#$%&'*+/=?^_`{|}~.-".contains(ch);
                    let mut prev = before[..start].chars().rev();
                    let extends_local_part =
                        prev.next().is_some_and(local) && prev.next().is_some_and(local);
                    if SCALE.as_ref().is_some_and(|re| re.is_match(&c[0]))
                        || UNIT.as_ref().is_some_and(|re| re.is_match(&c[0]))
                        || before[..start].ends_with("://")
                        || (c[0].starts_with("git@") && !extends_local_part)
                    {
                        c[0].to_string()
                    } else {
                        "[redacted]".to_string()
                    }
                })
                .into_owned(),
        );
    }
    if let Some(long) = LONG.as_ref() {
        out = Cow::Owned(
            long.replace_all(&out, |c: &regex::Captures| {
                if c[0].bytes().any(|b| b.is_ascii_digit()) && !path_or_slug(&c[0]) {
                    "[redacted]".to_string()
                } else {
                    c[0].to_string()
                }
            })
            .into_owned(),
        );
    }
    out.into_owned()
}

/// A run made of path or slug pieces, like `acme/web-frontend-monorepo/pull/1234/files`:
/// split on `/`, `-` and `_`, every piece is a number or a word, all lowercase, all
/// capitals or capitalized. A key mixes case and digits inside its pieces. At least one
/// piece must be a word: a run of numbers alone is not a path.
fn path_or_slug(run: &str) -> bool {
    let mut has_word = false;
    let pieces_fit = run.split(['/', '-', '_']).all(|piece| {
        if piece.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        has_word = true;
        let mut rest = piece.chars();
        let first_is_letter = rest.next().is_some_and(|c| c.is_ascii_alphabetic());
        let rest = rest.as_str();
        (first_is_letter && rest.bytes().all(|b| b.is_ascii_lowercase()))
            || piece.bytes().all(|b| b.is_ascii_uppercase())
    });
    pieces_fit && has_word
}

/// `Forgot password: add a reset link`: after a key name, a colon and a space, one plain
/// lowercase word that more words follow on its line is the next word of a sentence, not the
/// secret. `password: hunter2`, `password=hunter`, a quoted value and a word at the end of
/// the line are still secrets. Only `password`, `token`, `pwd` and `pass` read this way.
fn starts_a_sentence(matched: &str, after: &str) -> bool {
    let Some((name, value)) = matched.split_once(':') else {
        return false;
    };
    let name = name
        .trim_end_matches([' ', '\t'])
        .trim_start_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '"' | '\''))
        .to_ascii_lowercase();
    let word = value.trim_start_matches([' ', '\t']);
    let next = after.trim_start_matches([' ', '\t']);
    matches!(name.as_str(), "password" | "token" | "pwd" | "pass")
        && word.len() < value.len()
        && !word.is_empty()
        && word.bytes().all(|b| b.is_ascii_lowercase())
        && next.len() < after.len()
        && next.starts_with(|c: char| c.is_alphabetic())
        && !names_a_value(next)
}

/// Whether `text` starts with a name and its `:` or `=`, like `token: x`: the next
/// secret, not the next word of a sentence.
fn names_a_value(text: &str) -> bool {
    text.trim_start_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '-')
        .trim_start_matches([' ', '\t'])
        .starts_with([':', '='])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn free_text_is_summarized_never_stored() {
        let summary =
            free_text_summary("deploy with password: hunter2 and sk-abcdefghijklmnopqrstuvwx");
        assert_eq!(summary.length, 61);
        assert_eq!(
            summary.redacted_preview,
            "deploy with [redacted] and [redacted]"
        );
        assert_eq!(summary.sha256.len(), 64);
        assert_eq!(
            summary.sha256,
            sha256_hex("deploy with password: hunter2 and sk-abcdefghijklmnopqrstuvwx".as_bytes())
        );
        assert_ne!(summary.sha256, sha256_hex(b"other"));

        let long = "a".repeat(200);
        let summary = free_text_summary(&long);
        assert_eq!(
            summary.redacted_preview.chars().count(),
            FREE_TEXT_PREVIEW_CHARS
        );
        assert_eq!(summary.length, 200);
    }

    #[test]
    fn redact_value_hides_by_key_and_shape() {
        let params = json!({
            "target": "w1-2",
            "text": "please review token=abc123def and mail a@b.co",
            "keys": ["enter", "ctrl+c"],
            "env": {"API_TOKEN": "short", "PATH": "/usr/bin", "NOTE": "sk-abcdefghijklmnopqrstuv"},
            "count": 3,
            "argv": ["git", "push"]
        });
        let redacted = redact_value("", &params);
        assert_eq!(redacted["target"], "w1-2");
        assert_eq!(redacted["text"]["length"], 45);
        assert!(redacted["text"]["redacted_preview"]
            .as_str()
            .unwrap()
            .starts_with("please review [redacted]"));
        assert_eq!(redacted["keys"], json!(["enter", "ctrl+c"]));
        assert_eq!(redacted["env"]["API_TOKEN"], REDACTED);
        assert_eq!(redacted["env"]["PATH"], "/usr/bin");
        assert_eq!(redacted["env"]["NOTE"], REDACTED);
        assert_eq!(redacted["count"], 3);
        assert_eq!(redacted["argv"], json!(["git", "push"]));
        assert_eq!(redacted["target"], params["target"]);
    }

    #[test]
    fn keys_tokens_and_passwords_are_hidden() {
        let t =
            redact("use sk-abcdefghijklmnopqrstuv and mail me at a.b@example.com, token=xyz123");
        assert!(!t.contains("sk-abc"));
        assert!(!t.contains("example.com"));
        assert!(!t.contains("xyz123"));
        assert_eq!(redact("upgrade to react@18.3.1"), "upgrade to react@18.3.1");
        assert_eq!(
            redact("Move MYSQL_PWD=hunter2 out of the deploy script into the vault"),
            "Move [redacted] out of the deploy script into the vault"
        );
        assert_eq!(
            redact("Move DB_PASS=hunter2 out of the compose file into the vault"),
            "Move [redacted] out of the compose file into the vault"
        );
        assert_eq!(
            redact("Set the backup passphrase: tr0ub4dor in the new restic repo"),
            "Set the backup [redacted] in the new restic repo"
        );
        for (text, want) in [
            (r#"{"db_pass": "x y"}"#, "{[redacted]}"),
            (r#"{"MYSQL_PWD":"s3"}"#, "{[redacted]}"),
            ("PASS=x", "[redacted]"),
            ("DB_PASS = abc", "[redacted]"),
            ("run --pass=hunter2 now", "run --[redacted] now"),
            ("run -pass=hunter2 now", "run -[redacted] now"),
            ("run --password=hunter2 now", "run --[redacted] now"),
            (
                "Set password: hunter2 on the box",
                "Set [redacted] on the box",
            ),
            (
                "Set token: abc123def on the box",
                "Set [redacted] on the box",
            ),
            (
                "Forgot password: add a reset link",
                "Forgot password: add a reset link",
            ),
            (
                "Forgot token: rotate it next week",
                "Forgot token: rotate it next week",
            ),
            ("password: hunter2", "[redacted]"),
            (
                "export GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                "export GITHUB_TOKEN=[redacted]",
            ),
            (
                "postgres://app:hunter2@localhost:5432/app",
                "postgres://app:[redacted]@localhost:5432/app",
            ),
            (
                "Authorization: Basic YWRtaW46aHVudGVyMg==",
                "Authorization: Basic [redacted]",
            ),
            ("AKIAIOSFODNN7EXAMPLE stays out", "[redacted] stays out"),
            (
                "the key AIzaSyA-1234567890abcdefghijklmnopqrstu is here",
                "the key [redacted] is here",
            ),
        ] {
            assert_eq!(redact(text), want, "{text}");
        }
    }

    #[test]
    fn ordinary_text_stays_readable() {
        for text in [
            "Add a dark mode to the menu bar app",
            "src/components/dashboard/RevenueChartWidget.tsx needs a test",
            "upgrade to react@18.3.1",
            "wg-quick@wg0.service is a unit",
            "logo@2x.png is blurry",
            "ssh://git@github.com/acme/web is the remote",
            "git@github.com:acme/site.git is the remote",
            "The bypass cache is not the password cache",
            "compass calibration is a TODO",
            "rate limit the endpoint to 5 per minute",
            "a_very_long_snake_case_name_for_a_function_that_is_not_a_secret_at_all",
        ] {
            assert_eq!(redact(text), text, "{text}");
        }
        assert_eq!(redact("me@2x.io"), "[redacted]");
        assert_eq!(redact("o'git@example.com"), "o'[redacted]");
    }

    #[test]
    fn long_runs_with_digits_are_hidden_unless_they_are_paths() {
        assert_eq!(
            redact("hash 0123456789abcdef0123456789abcdef01234567 done"),
            "hash [redacted] done"
        );
        assert_eq!(
            redact("acme/web-frontend-monorepo/pull/1234/files"),
            "acme/web-frontend-monorepo/pull/1234/files"
        );
        assert_eq!(
            redact("_posts/2026-12-16-why-i-moved-to-a-static-site"),
            "_posts/2026-12-16-why-i-moved-to-a-static-site"
        );
    }
}
