//! Reading what `gh` prints: `pr view --json`, `pr list --json`, and
//! `pr checks --json` become the bounded records the API answers with. Nothing
//! here trusts a field to exist or to be well-formed; a reply that is not what
//! `gh` documents fails the call instead of producing a half record.

use serde_json::Value;

use crate::api::schema::{PrCheck, PrCheckBucket, PrInfo};
use crate::pr::fence;
use crate::pr::provider::ProviderError;

/// The `gh pr view --json` and `gh pr list --json` fields Orbix reads.
pub(crate) const PR_FIELDS: &str =
    "number,title,author,url,headRefName,baseRefName,state,isDraft,headRefOid,additions,deletions,changedFiles";
/// The `gh pr checks --json` fields Orbix reads.
pub(crate) const CHECK_FIELDS: &str = "name,state,bucket,link,workflow";

/// `gh pr checks` exits with this code while checks are pending; its JSON is
/// still printed.
pub(crate) const PENDING_EXIT_CODE: i32 = 8;

const MAX_NAME_CHARS: usize = 128;

fn text(value: &Value, key: &str, max_chars: usize) -> String {
    fence::identifier(
        value.get(key).and_then(Value::as_str).unwrap_or_default(),
        max_chars,
    )
}

fn count(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// One pull request record, or `None` when the reply does not describe one.
pub(crate) fn parse_pr(value: &Value) -> Option<PrInfo> {
    let number = value.get("number")?.as_u64()?;
    let author = value
        .get("author")
        .and_then(|author| author.get("login"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let head = text(value, "headRefName", MAX_NAME_CHARS);
    let base = text(value, "baseRefName", MAX_NAME_CHARS);
    if head.is_empty() || base.is_empty() {
        return None;
    }
    let head_sha = value
        .get("headRefOid")
        .and_then(Value::as_str)
        .filter(|oid| (6..=64).contains(&oid.len()) && oid.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_lowercase);
    Some(PrInfo {
        number,
        title: fence::line(
            value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            300,
        ),
        author: fence::identifier(author, MAX_NAME_CHARS),
        url: fence::url(value.get("url").and_then(Value::as_str).unwrap_or_default()),
        head,
        base,
        state: text(value, "state", 16).to_ascii_lowercase(),
        is_draft: value
            .get("isDraft")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        head_sha,
        additions: count(value, "additions"),
        deletions: count(value, "deletions"),
        changed_files: count(value, "changedFiles"),
    })
}

fn parse_json(text: &str, call: &str) -> Result<Value, ProviderError> {
    serde_json::from_str::<Value>(text.trim())
        .map_err(|err| ProviderError::Failed(format!("`{call}` did not print JSON: {err}")))
}

/// The pull requests `gh pr list --json` printed.
pub(crate) fn parse_prs(text: &str) -> Result<Vec<PrInfo>, ProviderError> {
    let value = parse_json(text, "gh pr list --json")?;
    let Some(items) = value.as_array() else {
        return Err(ProviderError::Failed(
            "`gh pr list --json` did not print a list".into(),
        ));
    };
    items
        .iter()
        .map(|item| {
            parse_pr(item).ok_or_else(|| {
                ProviderError::Failed(format!(
                    "`gh pr list --json` printed a pull request without a number or branch: {item}"
                ))
            })
        })
        .collect()
}

/// `gh`'s `bucket` as Orbix counts it. A value this build does not know counts
/// as a failure: it blocks a merge and ends a watch, the two ways a wrong
/// guess could hurt, and the raw `state` stays visible in the record.
fn bucket(value: &Value) -> PrCheckBucket {
    match value.get("bucket").and_then(Value::as_str) {
        Some("pass") => PrCheckBucket::Pass,
        Some("pending") => PrCheckBucket::Pending,
        Some("skipping") => PrCheckBucket::Skipping,
        Some("cancel") => PrCheckBucket::Cancel,
        _ => PrCheckBucket::Fail,
    }
}

/// The checks `gh pr checks --json` printed, failing ones first.
pub(crate) fn parse_checks(stdout: &str) -> Result<Vec<PrCheck>, ProviderError> {
    let value = parse_json(stdout, "gh pr checks --json")?;
    let Some(items) = value.as_array() else {
        return Err(ProviderError::Failed(
            "`gh pr checks --json` did not print a list".into(),
        ));
    };
    let mut checks: Vec<PrCheck> = items
        .iter()
        .map(|item| PrCheck {
            name: text(item, "name", MAX_NAME_CHARS),
            state: text(item, "state", 32),
            bucket: bucket(item),
            workflow: item
                .get("workflow")
                .and_then(Value::as_str)
                .filter(|workflow| !workflow.is_empty())
                .map(|workflow| fence::identifier(workflow, MAX_NAME_CHARS)),
            link: fence::url(item.get("link").and_then(Value::as_str).unwrap_or_default()),
        })
        .collect();
    checks.sort_by_key(|check| match check.bucket {
        PrCheckBucket::Fail | PrCheckBucket::Cancel => 0,
        PrCheckBucket::Pending => 1,
        PrCheckBucket::Pass => 2,
        PrCheckBucket::Skipping => 3,
    });
    Ok(checks)
}

/// The workflow run and job ids of a GitHub Actions check link, for
/// `gh run view <run> --job <job> --log-failed`; any other link is `None`.
pub(crate) fn actions_job(link: &str) -> Option<(String, Option<String>)> {
    let (_, path) = link.split_once("/actions/runs/")?;
    let mut segments = path.split('/');
    let run = digits(segments.next()?)?;
    let job = match segments.next() {
        Some("job") => Some(digits(segments.next()?)?),
        None | Some("") => None,
        Some(_) => return None,
    };
    Some((run, job))
}

/// Leading digits, so a query or a trailing slash never becomes part of an id.
fn digits(text: &str) -> Option<String> {
    let digits: String = text.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_requests_are_read_from_gh_json_and_bounded() {
        let pr = parse_pr(&serde_json::json!({
            "number": 42, "title": "Fix\u{1b}[31m login\n", "author": {"login": "octo\ncat"},
            "url": "javascript:alert(1)", "headRefName": "feat/login", "baseRefName": "main",
            "state": "OPEN", "isDraft": true, "headRefOid": "ABCDEF0123", "additions": 3,
            "deletions": null, "changedFiles": 1,
        }))
        .unwrap();
        assert_eq!(
            (pr.title.as_str(), pr.author.as_str(), pr.url.as_str()),
            ("Fix login", "octocat", "")
        );
        assert_eq!(
            (pr.head_sha.as_deref(), pr.additions, pr.deletions),
            (Some("abcdef0123"), Some(3), None)
        );
        assert_eq!(
            (pr.state.as_str(), pr.is_draft, pr.changed_files),
            ("open", true, Some(1))
        );
        assert!(parse_pr(&serde_json::json!({"title": "no number"})).is_none());
        assert!(
            parse_pr(&serde_json::json!({"number": 1, "headRefName": "x"})).is_none(),
            "a base is required"
        );
        let listed = parse_prs(r#"[{"number": 7, "title": "t", "author": {"login": "a"}, "url": "https://github.com/o/r/pull/7", "headRefName": "h", "baseRefName": "b", "state": "MERGED"}]"#).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, "merged");
        assert_eq!(parse_prs("[]").unwrap(), Vec::<PrInfo>::new());
        assert!(parse_prs("{}").is_err());
        assert!(parse_prs("not json").is_err());
        assert!(parse_prs(r#"[{"number": "seven"}]"#).is_err());
    }

    #[test]
    fn checks_are_read_sorted_by_severity_with_an_unknown_bucket_counting_as_failed() {
        let checks = parse_checks(
            r#"[
                {"name": "build", "state": "success", "bucket": "pass", "link": "https://github.com/o/r/actions/runs/11/job/12", "workflow": "CI"},
                {"name": "lint", "state": "failure", "bucket": "fail", "link": "https://ci.example/lint", "workflow": ""},
                {"name": "test", "state": "IN_PROGRESS", "bucket": "pending", "link": "", "workflow": "CI"},
                {"name": "odd", "state": "neutral", "bucket": "something-new", "link": "https://x"},
                {"name": "skip", "state": "skipped", "bucket": "skipping", "link": "https://x"}
            ]"#,
        )
        .unwrap();
        let names: Vec<&str> = checks.iter().map(|check| check.name.as_str()).collect();
        assert_eq!(names, ["lint", "odd", "test", "build", "skip"]);
        assert_eq!(checks[0].bucket, PrCheckBucket::Fail);
        assert_eq!(
            checks[1].bucket,
            PrCheckBucket::Fail,
            "an unknown bucket is a failure"
        );
        assert_eq!(checks[1].state, "neutral");
        assert_eq!(checks[2].bucket, PrCheckBucket::Pending);
        assert_eq!(
            (checks[3].workflow.as_deref(), checks[1].workflow.as_deref()),
            (Some("CI"), None)
        );
        assert_eq!(parse_checks("[]").unwrap(), Vec::<PrCheck>::new());
        assert!(parse_checks("{}").is_err());
        assert!(parse_checks("").is_err());
    }

    #[test]
    fn actions_links_name_a_run_and_maybe_a_job() {
        assert_eq!(
            actions_job("https://github.com/o/r/actions/runs/123/job/456?pr=1"),
            Some(("123".into(), Some("456".into())))
        );
        assert_eq!(
            actions_job("https://github.com/o/r/actions/runs/123"),
            Some(("123".into(), None))
        );
        assert_eq!(actions_job("https://github.com/o/r/actions/runs/"), None);
        assert_eq!(actions_job("https://github.com/o/r/pull/1"), None);
        assert_eq!(actions_job("https://ci.example/build/1"), None);
    }
}
