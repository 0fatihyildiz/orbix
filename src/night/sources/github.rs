//! GitHub issues assigned to the user or opened by them, through `gh`. Nothing
//! is sent anywhere: `gh search` is a read, and only when `gh` is installed and
//! logged in. An issue's text was written by someone else, so the prompts mark
//! it as data.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use time::OffsetDateTime;

use super::Item;
use crate::night::util;

/// The issues `gh search` lists for the user, or None when `gh` is not
/// installed or is not logged in.
pub(crate) fn issues(repos: &[PathBuf]) -> Option<Vec<Item>> {
    crate::night::agents::which("gh")?;
    let remotes = std::cell::RefCell::new(HashMap::<PathBuf, Vec<String>>::new());
    let remotes_of = |r: &Path| -> Vec<String> {
        remotes
            .borrow_mut()
            .entry(r.to_path_buf())
            .or_insert_with(|| remote_urls(r))
            .clone()
    };
    let mut items = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (flag, weight) in [("--assignee=@me", 2.0), ("--author=@me", 1.5)] {
        let mut cmd = Command::new("gh");
        cmd.args([
            "search",
            "issues",
            flag,
            "--state=open",
            "--limit=40",
            "--json=title,url,repository,body,updatedAt",
        ]);
        let out = util::run_capture(&mut cmd, Duration::from_secs(30))?;
        if !out.ok {
            continue;
        }
        let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&out.stdout) else {
            continue;
        };
        for row in rows {
            let url = row
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if !seen.insert(url.clone()) {
                continue;
            }
            let title = row.get("title").and_then(Value::as_str).unwrap_or_default();
            let body = row.get("body").and_then(Value::as_str).unwrap_or_default();
            let repo_name = row
                .pointer("/repository/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name_with_owner = row
                .pointer("/repository/nameWithOwner")
                .and_then(Value::as_str)
                .unwrap_or("");
            let local = local_repo(repos, repo_name, name_with_owner, remotes_of);
            items.push(Item {
                source: "GitHub issue".into(),
                location: url,
                text: util::cut(&title_and_body(title, body), 500),
                when: parse_time(row.get("updatedAt")),
                repo: local,
                weight,
                ended_with: None,
            });
        }
    }
    Some(items)
}

/// The local clone an issue of `name_with_owner` (like `foo/api`) belongs to:
/// the clone whose folder is named `name`, or else the one with a remote at
/// `owner/name`. None when nothing decides it.
fn local_repo(
    repos: &[PathBuf],
    name: &str,
    name_with_owner: &str,
    remotes: impl Fn(&Path) -> Vec<String>,
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let mut candidates: Vec<&PathBuf> = repos
        .iter()
        .filter(|r| r.file_name().is_some_and(|n| n.to_string_lossy() == name))
        .collect();
    if let [only] = candidates.as_slice() {
        return Some((*only).clone());
    }
    if name_with_owner.is_empty() {
        return None;
    }
    if candidates.is_empty() {
        candidates = repos.iter().collect();
    }
    candidates
        .into_iter()
        .find(|repo| {
            remotes(repo)
                .iter()
                .any(|url| url.ends_with(name_with_owner))
        })
        .cloned()
}

/// The URLs of a clone's remotes, without the `.git` suffix, as
/// `owner/name`: `git@github.com:acme/web.git` and
/// `https://github.com/acme/web.git` both read `acme/web`.
fn remote_urls(repo: &Path) -> Vec<String> {
    let Some(out) = util::git(repo, &["remote", "-v"], Duration::from_secs(10)) else {
        return Vec::new();
    };
    if !out.ok {
        return Vec::new();
    }
    let mut urls: Vec<String> = out
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|url| {
            let url = url.trim_end_matches('/');
            let url = url.strip_suffix(".git").unwrap_or(url);
            match url.split_once(':') {
                // git@github.com:acme/web
                Some((_, rest)) if !url.contains("://") => rest.to_string(),
                // https://github.com/acme/web: the owner and the name after the host.
                _ => match url.rsplit_once('/') {
                    Some((parent, name)) => {
                        let owner = parent.rsplit_once('/').map_or(parent, |(_, o)| o);
                        format!("{owner}/{name}")
                    }
                    None => url.to_string(),
                },
            }
        })
        .collect();
    urls.sort();
    urls.dedup();
    urls
}

fn title_and_body(title: &str, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() || body.eq_ignore_ascii_case(title) {
        title.to_string()
    } else {
        format!("{title} — {body}")
    }
}

fn parse_time(v: Option<&Value>) -> OffsetDateTime {
    v.and_then(Value::as_str)
        .and_then(|s| OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok())
        .unwrap_or_else(crate::night::clock::local_now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::night::util::testutil::TempDir;

    #[test]
    fn a_local_clone_is_matched_by_folder_name_then_by_remote() {
        let repos = vec![
            PathBuf::from("/home/me/foo/api"),
            PathBuf::from("/home/me/bar/api"),
            PathBuf::from("/home/me/code/api-server"),
            PathBuf::from("/home/me/code/other"),
        ];
        let one = vec![PathBuf::from("/home/me/foo/api")];
        assert_eq!(
            local_repo(&one, "api", "", |_| Vec::new()),
            one.first().cloned()
        );
        let remotes = |r: &Path| match r.file_name().and_then(|n| n.to_str()) {
            Some("bar") => Vec::new(),
            Some("api")
                if r.parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == "bar") =>
            {
                vec!["acme/api".to_string()]
            }
            Some("api-server") => vec!["acme/api".to_string()],
            _ => Vec::new(),
        };
        assert_eq!(
            local_repo(&repos, "api", "acme/api", remotes),
            Some(PathBuf::from("/home/me/bar/api"))
        );
        let only_server: Vec<PathBuf> = repos
            .iter()
            .filter(|r| r.ends_with("api-server"))
            .cloned()
            .collect();
        assert_eq!(
            local_repo(&only_server, "api", "acme/api", remotes),
            Some(PathBuf::from("/home/me/code/api-server"))
        );
        assert_eq!(
            local_repo(&repos, "nothing", "acme/api", remotes),
            Some(PathBuf::from("/home/me/bar/api"))
        );
        assert_eq!(local_repo(&repos, "nothing", "acme/none", remotes), None);
        assert_eq!(local_repo(&repos, "api", "", remotes), None);
        assert_eq!(local_repo(&repos, "", "acme/api", remotes), None);
    }

    #[test]
    fn remote_urls_read_owner_name_from_both_forms() {
        let root = TempDir::new("remotes");
        std::fs::create_dir_all(root.path().join("ssh")).unwrap();
        std::fs::create_dir_all(root.path().join("https")).unwrap();
        for (dir, url) in [
            ("ssh", "git@github.com:acme/web.git"),
            ("https", "https://github.com/acme/web.git"),
        ] {
            let repo = root.path().join(dir);
            assert!(
                util::git(&repo, &["init", "-q"], Duration::from_secs(20))
                    .unwrap()
                    .ok
            );
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(&repo)
                .args(["remote", "add", "origin", url]);
            assert!(
                util::run_capture(&mut cmd, Duration::from_secs(20))
                    .unwrap()
                    .ok
            );
            assert_eq!(remote_urls(&repo), ["acme/web"]);
        }
        assert!(remote_urls(&root.path().join("missing")).is_empty());
        assert_eq!(title_and_body("t", ""), "t");
        assert_eq!(title_and_body("t", "T"), "t");
        assert_eq!(title_and_body("t", "b"), "t — b");
    }
}
