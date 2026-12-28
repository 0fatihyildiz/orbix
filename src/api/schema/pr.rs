//! `pr.*`: pull requests through the user's own `gh`, with diffs and failed
//! checks delivered to the agent that owns the branch. Every method names the
//! checkout it acts on with an absolute `cwd`; the pull request is the one for
//! that checkout's current branch unless `branch` names another head branch.
//! Everything that comes back from GitHub is untrusted web content: it is
//! bounded, stripped of control characters, and delivered only behind a fence.

use serde::{Deserialize, Serialize};

use super::agents::AgentDelivery;
use super::worktrees::ManagedBy;
use crate::cli::projection::{boolean, cli_params, optional_text, Field, Input, ParseError};

fn cwd() -> Field<String> {
    Field::new(String::new())
}

fn branch() -> Field<Option<String>> {
    Field::new(None).input(optional_text("branch", "NAME").configure(|argument| {
        argument
            .help("Head branch of the pull request; the current branch of the checkout otherwise")
    }))
}

fn json() -> Field<bool> {
    Field::new(false).input(boolean("json", true))
}

fn timeout() -> Field<Option<u64>> {
    Field::new(None).input(
        Input::value("timeout", "DURATION", |slot: &mut Option<u64>, value: &str| {
            *slot = Some(
                crate::security::tokens::parse_ttl(value).map_err(|_| {
                    ParseError::Usage(format!(
                        "invalid --timeout {value}; use a duration like 30s, 10m, or 24h, or 0 for no limit"
                    ))
                })?,
            );
            Ok(())
        })
        .configure(|argument| {
            argument.help("Give up waiting after this long (default [pr] checks_timeout; 0 waits forever)")
        }),
    )
}

fn max_bytes() -> Field<Option<u64>> {
    Field::new(None).input(
        Input::value("max-bytes", "N", |slot: &mut Option<u64>, value: &str| {
            *slot = Some(value.parse().map_err(|_| {
                ParseError::Usage(format!(
                    "--max-bytes must be a non-negative integer, got {value}"
                ))
            })?);
            Ok(())
        })
        .configure(|argument| {
            argument.help("Most bytes of the diff to submit (default [pr] diff_max_bytes)")
        }),
    )
}

fn limit() -> Field<Option<u64>> {
    Field::new(None).input(
        Input::value("limit", "N", |slot: &mut Option<u64>, value: &str| {
            let limit: u64 = value.parse().map_err(|_| {
                ParseError::Usage(format!("--limit must be a positive integer, got {value}"))
            })?;
            if limit == 0 {
                return Err(ParseError::Usage("--limit must be at least 1".into()));
            }
            *slot = Some(limit);
            Ok(())
        })
        .configure(|argument| argument.help("Most pull requests to list (default 30)")),
    )
}

fn positional(name: &'static str, value_name: &'static str, index: usize) -> Input<String> {
    Input::positional(name, index, |slot: &mut String, value: &str| {
        *slot = value.to_owned();
        Ok(())
    })
    .value_name(value_name)
    .verbatim()
}

cli_params! {
    /// `pr.create`: `gh pr create` for the branch. Refused with `pr_no_commits`
    /// when the branch has no commit ahead of its base.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrCreateParams => PrCreateProjection {
        /// Absolute path of the checkout the branch lives in.
        pub cwd: String => cwd(),
        /// Title; `gh` takes it from the commits when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String> => Field::new(None).input(optional_text("title", "TEXT").verbatim()),
        /// File the body is read from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub body_file: Option<String> => Field::new(None).input(optional_text("body-file", "FILE").path()),
        /// Open it as a draft.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub draft: bool => Field::new(false).input(boolean("draft", true)),
        /// Base branch; `[pr] base` when omitted, else the repository default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub base: Option<String> => Field::new(None).input(optional_text("base", "BRANCH")),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// CLI-only: print the JSON response (the only output format).
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.list`: the open pull requests of the repository, newest first.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrListParams => PrListProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Only the pull request of this head branch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// Only pull requests opened by this login.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub author: Option<String> => Field::new(None).input(optional_text("author", "LOGIN")),
        /// Most pull requests to list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limit: Option<u64> => limit(),
        /// CLI-only: print the JSON envelope instead of columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.view`: one pull request.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrViewParams => PrViewProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// CLI-only: print the JSON envelope instead of `key: value` lines.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.diff`: submit the pull request's diff to the agent that owns the
    /// branch (or to `to`, or to every live member of `team`) as fenced,
    /// untrusted web content through `agent.send --mode queue`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrDiffParams => PrDiffProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// Deliver to this agent instead of the owner.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub to: Option<String> => Field::new(None).input(optional_text("to", "AGENT").configure(|argument| argument.conflicts_with("team"))),
        /// Deliver to every live member of this team instead of the owner.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None).input(optional_text("team", "TEAM").configure(|argument| argument.conflicts_with("to"))),
        /// Most bytes of the diff to submit; `[pr] diff_max_bytes` when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_bytes: Option<u64> => max_bytes(),
        /// CLI-only: print the JSON response (the only output format).
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.checks`: the checks of one pull request from `gh pr checks --json`.
    /// With `watch`, poll until none is pending and deliver the failed ones to
    /// the owner like `pr.route` does.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrChecksParams => PrChecksProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// Poll every `[pr] checks_poll` until no check is pending, then route
        /// the failures to the owner.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub watch: bool => Field::new(false).input(boolean("watch", true)),
        /// Longest to watch; `[pr] checks_timeout` when omitted, `0` for no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => timeout(),
        /// CLI-only: print the JSON envelope instead of columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.route`: deliver the failed checks of one pull request to the agent
    /// that owns the branch now; green checks deliver nothing.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrRouteParams => PrRouteProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// CLI-only: print the JSON response (the only output format).
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

fn merge_method(name: &'static str, others: [&'static str; 2]) -> Input<bool> {
    boolean(name, true)
        .configure(move |argument| argument.conflicts_with(others[0]).conflicts_with(others[1]))
}

cli_params! {
    /// `pr.merge`: `gh pr merge`. Refused with `pr_checks_not_green` while a
    /// check fails or is pending unless `auto` is set, and with `pr_owner_busy`
    /// while the owner of the branch is working or blocked.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrMergeParams => PrMergeProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub squash: bool => Field::new(false).input(merge_method("squash", ["merge", "rebase"]).configure(|argument| argument.help("Squash the commits into one"))),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub merge: bool => Field::new(false).input(merge_method("merge", ["squash", "rebase"]).configure(|argument| argument.help("Merge the commits with the base branch"))),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub rebase: bool => Field::new(false).input(merge_method("rebase", ["squash", "merge"]).configure(|argument| argument.help("Rebase the commits onto the base branch"))),
        /// Merge once the requirements are met instead of now.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub auto: bool => Field::new(false).input(boolean("auto", true)),
        /// Delete the branch after the merge.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub delete_branch: bool => Field::new(false).input(boolean("delete-branch", true)),
        /// CLI-only: print the JSON response (the only output format).
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.owner`: who owns a branch: the agent `pr.assign` named, else the
    /// agent working in a checkout of the branch, else the one team working in
    /// the repository.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrOwnerParams => PrOwnerProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// Head branch; the current branch when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => branch(),
        /// CLI-only: print the JSON envelope instead of columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `pr.assign`: record that an agent owns a branch of the repository. The
    /// record lives under `<state_dir>/pr/owners.json`, keyed by repository.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct PrAssignParams => PrAssignProjection {
        /// Absolute path of a checkout of the repository.
        pub cwd: String => cwd(),
        /// The head branch.
        pub branch: String => Field::new(String::new()).input(positional("branch", "BRANCH", 0)),
        /// The agent, by name.
        pub agent: String => Field::new(String::new()).input(positional("agent", "AGENT", 1)),
        /// CLI-only: print the JSON response (the only output format).
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

/// One pull request as `gh pr view --json` reports it, bounded and made safe
/// for a terminal: the title and the author are single lines without control
/// characters, and `url` is an `http(s)` URL or empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrInfo {
    pub number: u64,
    pub title: String,
    /// Author login.
    pub author: String,
    /// `https://…`, or empty when GitHub gave no usable URL.
    pub url: String,
    /// Head branch.
    pub head: String,
    /// Base branch.
    pub base: String,
    /// `open`, `closed`, or `merged`.
    pub state: String,
    pub is_draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<u64>,
}

/// How a check counts toward merging: `gh`'s own `bucket`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PrCheckBucket {
    #[default]
    Pass,
    /// Failed, errored, or timed out.
    Fail,
    /// Queued or running.
    Pending,
    /// Skipped by a condition; does not count against a merge.
    Skipping,
    /// Cancelled; counts against a merge like a failure.
    Cancel,
}

/// One check of a pull request from `gh pr checks --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrCheck {
    pub name: String,
    /// `gh`'s `state`: `success`, `failure`, `pending`, `skipped`, …
    pub state: String,
    pub bucket: PrCheckBucket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// `https://…`, or empty when the check has no usable link.
    pub link: String,
}

/// Where the owner of a branch came from, in the order `pr.owner` tries.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PrOwnerSource {
    /// `pr.assign` named the agent for the branch.
    #[default]
    Assigned,
    /// The agent works in a checkout of the branch.
    Worktree,
    /// The one team whose agents work in the repository.
    Team,
}

/// The checkout the owning agent works in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrWorktree {
    pub path: String,
    pub managed_by: ManagedBy,
}

/// The agent that owns a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrOwner {
    pub branch: String,
    pub source: PrOwnerSource,
    /// The owning agent, for `assigned` and `worktree`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Its pane while it is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    /// The owning team, for `team`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// The panes of the team's live members in the repository, for `team`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// The checkout of the branch the owning agent works in, for `worktree`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PrWorktree>,
}

/// One message `pr.diff`, `pr.route`, or `pr.checks --watch` stored for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrDelivery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub pane_id: String,
    /// The stored message's id, as `agent inbox` lists it.
    pub message_id: String,
    /// How `agent send --mode queue` placed it: `injected` into an idle agent
    /// now, or `queued` for a working, blocked, or unknown one.
    pub delivery: AgentDelivery,
    pub bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn pr_create_flags_parse() {
        let params = crate::cli::projection::parse(
            crate::cli::projection::command("create", PrCreateProjection::arguments()),
            &values(&[
                "--title",
                "Fix",
                "--body-file",
                "b.md",
                "--draft",
                "--base",
                "dev",
                "--branch",
                "feat",
                "--json",
            ]),
            PrCreateProjection::from_matches,
        )
        .unwrap();
        assert_eq!(
            (
                params.title.as_deref(),
                params.body_file.as_deref(),
                params.base.as_deref(),
                params.branch.as_deref()
            ),
            (Some("Fix"), Some("b.md"), Some("dev"), Some("feat"))
        );
        assert!(params.draft && params.json);
        assert_eq!(params.cwd, "");
        let params = crate::cli::projection::parse(
            crate::cli::projection::command("create", PrCreateProjection::arguments()),
            &values(&["--title", "--not-a-flag"]),
            PrCreateProjection::from_matches,
        )
        .unwrap();
        assert_eq!(
            params.title.as_deref(),
            Some("--not-a-flag"),
            "a title may start with dashes"
        );
    }

    #[test]
    fn pr_checks_and_diff_parse_their_bounds() {
        let params = crate::cli::projection::parse(
            crate::cli::projection::command("checks", PrChecksProjection::arguments()),
            &values(&["--watch", "--timeout", "90s", "--branch", "feat"]),
            PrChecksProjection::from_matches,
        )
        .unwrap();
        assert!(params.watch);
        assert_eq!(
            (params.timeout_ms, params.branch.as_deref()),
            (Some(90_000), Some("feat"))
        );
        for bad in [vec!["--timeout", "soon"], vec!["--timeout", "2m30s"]] {
            let error = crate::cli::projection::parse(
                crate::cli::projection::command("checks", PrChecksProjection::arguments()),
                &values(&bad),
                PrChecksProjection::from_matches,
            )
            .unwrap_err();
            assert!(
                matches!(&error, ParseError::Usage(message) if message.contains("--timeout")),
                "{bad:?}: {error:?}"
            );
        }
        let params = crate::cli::projection::parse(
            crate::cli::projection::command("diff", PrDiffProjection::arguments()),
            &values(&["--max-bytes", "4096", "--to", "worker"]),
            PrDiffProjection::from_matches,
        )
        .unwrap();
        assert_eq!(
            (
                params.max_bytes,
                params.to.as_deref(),
                params.team.as_deref()
            ),
            (Some(4096), Some("worker"), None)
        );
        assert!(crate::cli::projection::parse(
            crate::cli::projection::command("diff", PrDiffProjection::arguments()),
            &values(&["--max-bytes", "big"]),
            PrDiffProjection::from_matches,
        )
        .is_err());
        assert!(crate::cli::projection::parse(
            crate::cli::projection::command("diff", PrDiffProjection::arguments()),
            &values(&["--to", "a", "--team", "b"]),
            PrDiffProjection::from_matches,
        )
        .is_err());
    }

    #[test]
    fn pr_merge_takes_one_method_and_pr_list_bounds_its_limit() {
        let merge = |raw: &[&str]| {
            crate::cli::projection::parse(
                crate::cli::projection::command("merge", PrMergeProjection::arguments()),
                &values(raw),
                PrMergeProjection::from_matches,
            )
        };
        let params = merge(&["--squash", "--auto", "--delete-branch"]).unwrap();
        assert!(params.squash && params.auto && params.delete_branch && !params.merge);
        assert!(merge(&["--squash", "--merge"]).is_err());
        assert!(merge(&["--rebase", "--merge"]).is_err());
        let list = |raw: &[&str]| {
            crate::cli::projection::parse(
                crate::cli::projection::command("list", PrListProjection::arguments()),
                &values(raw),
                PrListProjection::from_matches,
            )
        };
        let params = list(&["--author", "octocat", "--limit", "5", "--branch", "feat"]).unwrap();
        assert_eq!(
            (
                params.author.as_deref(),
                params.limit,
                params.branch.as_deref()
            ),
            (Some("octocat"), Some(5), Some("feat"))
        );
        assert!(list(&["--limit", "0"]).is_err());
        assert!(list(&["--limit", "many"]).is_err());
        let params = crate::cli::projection::parse(
            crate::cli::projection::command("assign", PrAssignProjection::arguments()),
            &values(&["feat/x", "worker"]),
            PrAssignProjection::from_matches,
        )
        .unwrap();
        assert_eq!(
            (params.branch.as_str(), params.agent.as_str()),
            ("feat/x", "worker")
        );
    }
}
