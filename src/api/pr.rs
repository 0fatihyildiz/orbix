//! `pr.*`: pull requests through the user's own `gh`, answered on the api
//! connection thread so `gh` never blocks the app loop. Everything that goes
//! to an agent is composed here as fenced untrusted web content and submitted
//! through the same `agent.send --mode queue` the app answers for a client;
//! each delivery is one `pr.route` line in the audit journal.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use super::agent_spawn::{dispatch, encode_error, encode_success};
use super::schema::{
    AgentDelivery, AgentInfo, AgentMessageMode, AgentSendParams, AgentStatus, EmptyParams,
    ErrorBody, ErrorResponse, Method, PrAssignParams, PrCheck, PrCheckBucket, PrChecksParams,
    PrCreateParams, PrDelivery, PrDiffParams, PrInfo, PrListParams, PrMergeParams, PrOwner,
    PrOwnerParams, PrOwnerSource, PrRouteParams, PrViewParams, PrWorktree, ResponseResult,
    TargetCandidate,
};
use super::ApiRequestSender;
use crate::app::agents::{
    valid_agent_name, valid_agent_team, INVALID_AGENT_NAME_MESSAGE, INVALID_AGENT_TEAM_MESSAGE,
};
use crate::app::web_sender_stamp;
use crate::pr::fence::{self, FailedCheck, MAX_LOG_BYTES};
use crate::pr::gh::{self, PENDING_EXIT_CODE};
use crate::pr::owners::Owners;
use crate::pr::provider::{Provider, ProviderError, MAX_DIFF_BYTES, MAX_JSON_BYTES};
use crate::pr::resolve::{self, Member, Owner, OwnerError, Repository, RepositoryError};
use crate::security::audit::{Actor, Outcome};
use crate::security::Security;

/// The audit journal's name for every delivery of pull request content.
const ROUTE_METHOD: &str = "pr.route";
/// `gh pr list`'s own default when `limit` is not given.
const DEFAULT_LIST_LIMIT: u64 = 30;
/// Shortest pause between two polls, whatever `[pr] checks_poll` says.
const MIN_POLL: Duration = Duration::from_millis(250);

/// A refusal: an error code, its message, and the panes an ambiguity lists.
#[derive(Debug)]
struct Refusal {
    code: &'static str,
    message: String,
    candidates: Vec<TargetCandidate>,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            candidates: Vec::new(),
        }
    }

    /// `ambiguous_target` naming every pane the owner could be, so a client can
    /// pick one with `pr assign`.
    fn ambiguous(message: String, agents: &[AgentInfo], pane_ids: &[String]) -> Self {
        Self {
            code: "ambiguous_target",
            message,
            candidates: agents
                .iter()
                .filter(|agent| pane_ids.contains(&agent.pane_id))
                .map(|agent| TargetCandidate {
                    terminal_id: agent.terminal_id.clone(),
                    pane_id: agent.pane_id.clone(),
                    workspace_id: agent.workspace_id.clone(),
                    tab_id: agent.tab_id.clone(),
                    cwd: agent.cwd.clone(),
                    agent_status: agent.agent_status,
                })
                .collect(),
        }
    }

    fn encode(&self, id: &str) -> String {
        if self.candidates.is_empty() {
            return encode_error(id, self.code, &self.message);
        }
        serde_json::to_string(&ErrorResponse {
            id: id.to_owned(),
            error: ErrorBody::with_candidates(
                self.code,
                self.message.clone(),
                self.candidates.clone(),
            ),
        })
        .unwrap_or_else(|_| "{}".to_owned())
    }
}

impl From<ProviderError> for Refusal {
    fn from(error: ProviderError) -> Self {
        Self::new(error.code(), error.message())
    }
}

type Answer = Result<ResponseResult, Refusal>;

/// A pane to deliver to, with its agent's name.
type Recipients = Vec<(Option<String>, String)>;

/// What a handler needs beyond its parameters: the request id its
/// sub-requests are tagged with, the app channel, the journal, and who asked.
struct Ctx<'a> {
    id: &'a str,
    api_tx: &'a ApiRequestSender,
    security: &'a Security,
    actor: &'a Actor,
}

/// Every `pr.*` method. `actor` is who asked, as the journal names them.
pub(super) fn handle(
    id: &str,
    method: Method,
    security: &Security,
    api_tx: &ApiRequestSender,
    actor: &Actor,
) -> String {
    let ctx = Ctx {
        id,
        api_tx,
        security,
        actor,
    };
    let answer = match method {
        Method::PrList(params) => list(params),
        Method::PrView(params) => view(params),
        Method::PrOwner(params) => owner(&ctx, params),
        Method::PrChecks(params) => checks(&ctx, params),
        Method::PrCreate(params) => create(params),
        Method::PrAssign(params) => assign(params),
        Method::PrDiff(params) => diff(&ctx, params),
        Method::PrRoute(params) => route(&ctx, params),
        Method::PrMerge(params) => merge(&ctx, params),
        _ => Err(Refusal::new("invalid_request", "not a pr method")),
    };
    match answer {
        Ok(result) => encode_success(id.to_owned(), result),
        Err(refusal) => refusal.encode(id),
    }
}

/// The checkout a request names: an absolute path to a directory.
fn checkout_dir(cwd: &str) -> Result<PathBuf, Refusal> {
    let path = Path::new(cwd);
    if !path.is_absolute() {
        return Err(Refusal::new(
            "invalid_cwd",
            format!("cwd {cwd:?} must be an absolute path"),
        ));
    }
    if !path.is_dir() {
        return Err(Refusal::new(
            "invalid_cwd",
            format!("cwd {cwd:?} is not a directory"),
        ));
    }
    Ok(path.to_path_buf())
}

/// The provider for `cwd`, checked: `gh` is installed and logged in.
fn ready(cwd: &str) -> Result<(PathBuf, Provider), Refusal> {
    let dir = checkout_dir(cwd)?;
    let provider = Provider::new(&dir);
    provider.auth_status()?;
    Ok((dir, provider))
}

/// `[pr]` as the config file has it now.
fn config() -> crate::config::PrConfig {
    crate::config::Config::load().config.pr
}

fn cleaned(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// The branch a request names: trimmed, and a valid Git branch name. A value that
/// starts with `-` is refused here, since every `gh` invocation takes the branch as
/// a bare word, where it would otherwise pass as one of `gh`'s own options.
fn named_branch(branch: Option<&str>) -> Result<Option<&str>, Refusal> {
    match cleaned(branch) {
        Some(branch) if valid_branch(branch) => Ok(Some(branch)),
        Some(branch) => Err(Refusal::new(
            "invalid_params",
            format!("branch {branch:?} is not a valid Git branch name"),
        )),
        None => Ok(None),
    }
}

/// The branch a request names, else the current branch of the checkout.
fn branch_of(dir: &Path, branch: Option<&str>) -> Result<String, Refusal> {
    match named_branch(branch)? {
        Some(branch) => Ok(branch.to_owned()),
        None => {
            if crate::workspace::git_space_metadata(dir).is_none() {
                return Err(Refusal::new(
                    "not_git_worktree",
                    "orbix pr requires a directory inside a Git work tree",
                ));
            }
            resolve::current_branch(dir).ok_or_else(|| {
                Refusal::new(
                    "invalid_request",
                    "the checkout has no current branch (detached HEAD); name the branch with --branch",
                )
            })
        }
    }
}

/// `gh`'s "no pull requests found for branch" as `pr_not_found`; anything else
/// stays the provider error it is.
fn not_found(error: ProviderError, branch: Option<&str>) -> Refusal {
    if matches!(&error, ProviderError::Failed(message) if message.to_ascii_lowercase().contains("no pull requests found"))
    {
        return Refusal::from(ProviderError::NotFound(format!(
            "GitHub has no pull request for branch {}",
            cleaned(branch).unwrap_or("the current branch")
        )));
    }
    Refusal::from(error)
}

/// `gh pr view [branch] --json …`.
fn pr_info(provider: &Provider, branch: Option<&str>) -> Result<PrInfo, Refusal> {
    let mut args = vec!["pr", "view"];
    args.extend(named_branch(branch)?);
    args.extend(["--json", gh::PR_FIELDS]);
    let output = provider
        .gh(&args, MAX_JSON_BYTES)
        .map_err(|e| not_found(e, branch))?;
    if !output.exited_with(0) {
        return Err(not_found(
            ProviderError::Failed(format!("`gh pr view` failed ({})", output.stderr_quote())),
            branch,
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        Refusal::new(
            "pr_failed",
            format!("`gh pr view --json` did not print JSON: {err}"),
        )
    })?;
    gh::parse_pr(&value).ok_or_else(|| {
        Refusal::new(
            "pr_failed",
            "`gh pr view --json` printed a pull request without a number or branch",
        )
    })
}

/// `gh pr checks [branch] --json …`. `gh` exits 1 for failed checks and 8 for
/// pending ones, printing the JSON in both cases; exit 1 with no JSON is its
/// "no checks reported", which is an empty list here.
fn pr_checks(provider: &Provider, branch: Option<&str>) -> Result<Vec<PrCheck>, Refusal> {
    let mut args = vec!["pr", "checks"];
    args.extend(named_branch(branch)?);
    args.extend(["--json", gh::CHECK_FIELDS]);
    let output = provider
        .gh(&args, MAX_JSON_BYTES)
        .map_err(|e| not_found(e, branch))?;
    let stderr = output.stderr.to_ascii_lowercase();
    if matches!(output.code, Some(0 | 1 | PENDING_EXIT_CODE)) {
        if let Ok(checks) = gh::parse_checks(&String::from_utf8_lossy(&output.stdout)) {
            return Ok(checks);
        }
        if output.exited_with(1) && stderr.contains("no checks reported") {
            return Ok(Vec::new());
        }
    }
    Err(not_found(
        ProviderError::Failed(format!(
            "`gh pr checks` exited with status {:?} ({})",
            output.code,
            output.stderr_quote()
        )),
        branch,
    ))
}

/// Every live agent, through `agent.list`.
fn agents(ctx: &Ctx) -> Result<Vec<AgentInfo>, Refusal> {
    match dispatch(
        ctx.id,
        "agents",
        Method::AgentList(EmptyParams {}),
        ctx.api_tx,
    ) {
        Ok(ResponseResult::AgentList { agents }) => Ok(agents),
        Ok(_) => Err(Refusal::new(
            "internal_error",
            "agent.list returned an unexpected result",
        )),
        Err(response) => Err(Refusal::new(
            "server_unavailable",
            format!("agent.list failed: {response}"),
        )),
    }
}

fn members(agents: &[AgentInfo]) -> Vec<Member> {
    agents
        .iter()
        .map(|agent| {
            Member::new(
                agent.name.as_deref(),
                agent.team.as_deref(),
                &agent.pane_id,
                agent.cwd.as_deref().or(agent.foreground_cwd.as_deref()),
                agent.agent_status,
            )
        })
        .collect()
}

/// The repository of the checkout, with every checkout it has.
fn repository(provider: &Provider, dir: &Path) -> Result<Repository, Refusal> {
    resolve::repository(provider, dir).map_err(|error| match error {
        RepositoryError::NotGitWorktree => Refusal::new(
            "not_git_worktree",
            "orbix pr requires a directory inside a Git work tree",
        ),
        RepositoryError::Provider(error) => Refusal::from(error),
    })
}

/// What resolving the owner of a branch came to.
enum Resolved {
    Owner(Owner, Vec<AgentInfo>),
    /// Nobody owns the branch; the message says why.
    Nobody(String),
    /// The live agents or the repository could not be read, or several agents
    /// could be the owner; the agents are the ones the refusal may list.
    Refused(Refusal, Vec<AgentInfo>),
}

/// The owner of `branch` as the rules see it, with the live agents they were
/// read from, so a caller can decide what "nobody" or "several" means for it.
fn resolve_owner(ctx: &Ctx, provider: &Provider, dir: &Path, branch: &str) -> Resolved {
    let agents = match agents(ctx) {
        Ok(agents) => agents,
        Err(refusal) => return Resolved::Refused(refusal, Vec::new()),
    };
    let repository = match repository(provider, dir) {
        Ok(repository) => repository,
        Err(refusal) => return Resolved::Refused(refusal, agents),
    };
    let assigned = Owners::open(&crate::config::state_dir()).assigned(&repository.key, branch);
    match resolve::resolve(
        branch,
        assigned.as_deref(),
        &members(&agents),
        &repository.checkouts,
    ) {
        Ok(owner) => Resolved::Owner(owner, agents),
        Err(OwnerError::Unknown(message)) => Resolved::Nobody(message),
        Err(OwnerError::Ambiguous {
            message,
            candidates,
        }) => Resolved::Refused(Refusal::ambiguous(message, &agents, &candidates), agents),
    }
}

/// The owner, or the refusal that says why there is none. `nobody` is the code
/// for an owner that is simply missing.
fn the_owner(resolved: Resolved, nobody: &'static str) -> Result<(Owner, Vec<AgentInfo>), Refusal> {
    match resolved {
        Resolved::Owner(owner, agents) => Ok((owner, agents)),
        Resolved::Nobody(message) => Err(Refusal::new(nobody, message)),
        Resolved::Refused(refusal, _) => Err(refusal),
    }
}

/// The owner as `pr.owner` reports it.
fn owner_record(owner: &Owner, branch: &str) -> PrOwner {
    match owner {
        Owner::Assigned { agent, pane_id } => PrOwner {
            branch: branch.to_owned(),
            source: PrOwnerSource::Assigned,
            agent: Some(agent.clone()),
            pane_id: Some(pane_id.clone()),
            team: None,
            members: Vec::new(),
            worktree: None,
        },
        Owner::Worktree {
            agent,
            pane_id,
            checkout,
        } => PrOwner {
            branch: branch.to_owned(),
            source: PrOwnerSource::Worktree,
            agent: Some(agent.clone()),
            pane_id: Some(pane_id.clone()),
            team: None,
            members: Vec::new(),
            worktree: Some(PrWorktree {
                path: checkout.path.display().to_string(),
                managed_by: checkout.managed_by,
            }),
        },
        Owner::Team { team, members } => PrOwner {
            branch: branch.to_owned(),
            source: PrOwnerSource::Team,
            agent: None,
            pane_id: None,
            team: Some(team.clone()),
            members: members.iter().map(|(_, pane_id)| pane_id.clone()).collect(),
            worktree: None,
        },
    }
}

/// The panes an owner delivers to.
fn recipients(owner: &Owner) -> Recipients {
    match owner {
        Owner::Assigned { agent, pane_id } | Owner::Worktree { agent, pane_id, .. } => {
            vec![(Some(agent.clone()), pane_id.clone())]
        }
        Owner::Team { members, .. } => members
            .iter()
            .map(|(agent, pane_id)| (Some(agent.clone()), pane_id.clone()))
            .collect(),
    }
}

fn journal_params(
    request: &str,
    pr: &PrInfo,
    agent: Option<&str>,
    pane_id: &str,
    delivery: AgentDelivery,
    bytes: usize,
) -> serde_json::Value {
    json!({
        "request": request,
        "pr": pr.number,
        "branch": pr.head,
        "agent": agent,
        "pane_id": pane_id,
        "delivery": delivery,
        "bytes": bytes,
    })
}

/// Submits `body` to each recipient through `agent.send --mode queue`, speaking
/// as the web, and writes one `pr.route` journal line per delivery.
fn deliver(
    ctx: &Ctx,
    request: &str,
    pr: &PrInfo,
    body: &str,
    recipients: &Recipients,
) -> Result<Vec<PrDelivery>, Refusal> {
    let mut delivered = Vec::new();
    for (name, pane_id) in recipients {
        let sent = dispatch(
            ctx.id,
            "send",
            Method::AgentSend(AgentSendParams {
                caller_pid: None,
                to: pane_id.clone(),
                text: body.to_owned(),
                from_pane_id: None,
                team: false,
                inject: true,
                interrupt: false,
                wait: false,
                timeout_ms: None,
                mode: AgentMessageMode::Queue,
                from_user: None,
                sender_kind: Some(web_sender_stamp(fence::WEB_SOURCE)),
            }),
            ctx.api_tx,
        );
        let (message, delivery, agent) = match sent {
            Ok(ResponseResult::AgentMessageSent {
                message,
                delivery,
                agent,
            }) => (message, delivery, agent),
            Ok(_) => {
                return Err(Refusal::new(
                    "internal_error",
                    "agent.send returned an unexpected result",
                ))
            }
            Err(response) => {
                ctx.security.audit().append(
                    ctx.actor.clone(),
                    ROUTE_METHOD,
                    journal_params(
                        request,
                        pr,
                        name.as_deref(),
                        pane_id,
                        AgentDelivery::Inbox,
                        body.len(),
                    ),
                    Outcome::Error,
                    Some("agent_send_failed"),
                );
                return Err(Refusal::new(
                    "pr_failed",
                    format!("agent.send to pane {pane_id} failed: {response}"),
                ));
            }
        };
        let Some(agent) = agent else {
            return Err(Refusal::new(
                "internal_error",
                "agent.send stored the message without naming its recipient",
            ));
        };
        let agent_name = agent.name.clone().or_else(|| name.clone());
        ctx.security.audit().append(
            ctx.actor.clone(),
            ROUTE_METHOD,
            journal_params(
                request,
                pr,
                agent_name.as_deref(),
                &agent.pane_id,
                delivery,
                body.len(),
            ),
            Outcome::Ok,
            None,
        );
        delivered.push(PrDelivery {
            agent: agent_name,
            pane_id: agent.pane_id,
            message_id: message.id,
            delivery,
            bytes: body.len(),
        });
    }
    Ok(delivered)
}

fn list(params: PrListParams) -> Answer {
    let (_, provider) = ready(&params.cwd)?;
    let mut args = vec!["pr", "list", "--state", "open"];
    if let Some(branch) = named_branch(params.branch.as_deref())? {
        args.extend(["--head", branch]);
    }
    if let Some(author) = cleaned(params.author.as_deref()) {
        args.extend(["--author", author]);
    }
    let limit = params.limit.unwrap_or(DEFAULT_LIST_LIMIT).to_string();
    args.extend(["--limit", &limit, "--json", gh::PR_FIELDS]);
    let output = provider.gh(&args, MAX_JSON_BYTES)?;
    if !output.exited_with(0) {
        return Err(Refusal::new(
            "pr_failed",
            format!("`gh pr list` failed ({})", output.stderr_quote()),
        ));
    }
    let prs = gh::parse_prs(&String::from_utf8_lossy(&output.stdout))?;
    Ok(ResponseResult::PrList { prs })
}

fn view(params: PrViewParams) -> Answer {
    let (_, provider) = ready(&params.cwd)?;
    let pr = pr_info(&provider, params.branch.as_deref())?;
    Ok(ResponseResult::PrView { pr: Box::new(pr) })
}

fn owner(ctx: &Ctx, params: PrOwnerParams) -> Answer {
    let dir = checkout_dir(&params.cwd)?;
    let provider = Provider::new(&dir);
    let branch = branch_of(&dir, params.branch.as_deref())?;
    let (owner, _) = the_owner(
        resolve_owner(ctx, &provider, &dir, &branch),
        "pr_owner_unknown",
    )?;
    Ok(ResponseResult::PrOwner {
        owner: Box::new(owner_record(&owner, &branch)),
    })
}

/// Git's rules for a branch name, as far as a record needs them.
fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 255
        && !branch.starts_with('-')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
}

fn assign(params: PrAssignParams) -> Answer {
    let branch = params.branch.trim();
    if !valid_branch(branch) {
        return Err(Refusal::new(
            "invalid_params",
            format!("branch {branch:?} is not a valid Git branch name"),
        ));
    }
    let agent = params.agent.trim();
    if !valid_agent_name(agent) {
        return Err(Refusal::new(
            "invalid_agent_name",
            INVALID_AGENT_NAME_MESSAGE,
        ));
    }
    let dir = checkout_dir(&params.cwd)?;
    let repository = repository(&Provider::new(&dir), &dir)?;
    Owners::open(&crate::config::state_dir())
        .assign(&repository.key, branch, agent)
        .map_err(|err| {
            Refusal::new(
                "pr_assign_failed",
                format!("could not record the assignment: {err}"),
            )
        })?;
    Ok(ResponseResult::PrAssigned {
        branch: branch.to_owned(),
        agent: agent.to_owned(),
    })
}

/// Commits on `HEAD` that `base` does not have, when the base can be resolved
/// locally: the given base, else the remote `origin`'s head, as a remote or a
/// local ref. `Ok(None)` when Git cannot answer and `gh` decides.
fn commits_ahead(provider: &Provider, base: Option<&str>) -> Result<Option<u64>, ProviderError> {
    let base = match base {
        Some(base) => base.to_owned(),
        None => {
            let head = provider.git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])?;
            if !head.exited_with(0) {
                return Ok(None);
            }
            match String::from_utf8_lossy(&head.stdout)
                .trim()
                .strip_prefix("origin/")
            {
                Some(base) if !base.is_empty() => base.to_owned(),
                _ => return Ok(None),
            }
        }
    };
    let reference = ["refs/remotes/origin/", "refs/heads/"]
        .iter()
        .find_map(|prefix| {
            let output = provider
                .git(&[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{prefix}{base}"),
                ])
                .ok()?;
            output.exited_with(0).then(|| format!("{prefix}{base}"))
        });
    let Some(reference) = reference else {
        return Ok(None);
    };
    let output = provider.git(&["rev-list", "--count", &format!("{reference}..HEAD")])?;
    if !output.exited_with(0) {
        return Ok(None);
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok())
}

fn create(params: PrCreateParams) -> Answer {
    let (dir, provider) = ready(&params.cwd)?;
    let branch = branch_of(&dir, params.branch.as_deref())?;
    let config = config();
    let base = cleaned(params.base.as_deref()).or_else(|| config.base());
    if let Some(0) = commits_ahead(&provider, base)? {
        return Err(Refusal::new(
            "pr_no_commits",
            format!(
                "branch {branch} has no commit ahead of {}; nothing to open a pull request with",
                base.unwrap_or("the base branch")
            ),
        ));
    }
    let mut args = vec!["pr", "create", "--head", branch.as_str()];
    if let Some(title) = params
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
    {
        args.extend(["--title", title]);
    }
    if let Some(body_file) = params.body_file.as_deref().filter(|file| !file.is_empty()) {
        args.extend(["--body-file", body_file]);
    }
    if params.draft {
        args.push("--draft");
    }
    if let Some(base) = base {
        args.extend(["--base", base]);
    }
    let output = provider.gh(&args, MAX_JSON_BYTES)?;
    if output
        .stderr
        .to_ascii_lowercase()
        .contains("no commits between")
    {
        return Err(Refusal::new(
            "pr_no_commits",
            format!(
                "GitHub sees no commit between {branch} and {}; nothing to open a pull request with",
                base.unwrap_or("the base branch")
            ),
        ));
    }
    if !output.exited_with(0) {
        return Err(Refusal::new(
            "pr_failed",
            format!("`gh pr create` failed ({})", output.stderr_quote()),
        ));
    }
    let url = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(fence::url)
        .find(|url| !url.is_empty())
        .ok_or_else(|| Refusal::new("pr_failed", "`gh pr create` printed no pull request URL"))?;
    Ok(ResponseResult::PrCreated {
        url,
        head: branch,
        base: base.unwrap_or_default().to_owned(),
    })
}

/// The diff of a pull request as text.
fn pr_diff(provider: &Provider, branch: Option<&str>) -> Result<String, Refusal> {
    let mut args = vec!["pr", "diff"];
    args.extend(named_branch(branch)?);
    let output = provider.gh(&args, MAX_DIFF_BYTES)?;
    if !output.exited_with(0) {
        return Err(Refusal::from(ProviderError::Failed(format!(
            "`gh pr diff` failed ({})",
            output.stderr_quote()
        ))));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Saves a truncated diff whole, for the agent to read the rest of.
fn save_diff(pr: &PrInfo, diff: &str) -> Result<PathBuf, Refusal> {
    let dir = crate::config::state_dir().join("pr");
    let failed = |err: std::io::Error, path: &Path| {
        Refusal::new(
            "pr_diff_save_failed",
            format!("could not write {}: {err}", path.display()),
        )
    };
    crate::security::create_private_dir(&dir).map_err(|err| failed(err, &dir))?;
    let path = dir.join(format!("{}.diff", pr.number));
    crate::security::write_private_file(&path, diff.as_bytes())
        .map_err(|err| failed(err, &path))?;
    Ok(path)
}

/// The recipients `to` or `team` names, when the request named them instead of
/// the owner.
fn named_recipients(ctx: &Ctx, params: &PrDiffParams) -> Result<Option<Recipients>, Refusal> {
    if let Some(team) = cleaned(params.team.as_deref()) {
        if !valid_agent_team(team) {
            return Err(Refusal::new(
                "invalid_agent_team",
                INVALID_AGENT_TEAM_MESSAGE,
            ));
        }
        let members: Recipients = agents(ctx)?
            .iter()
            .filter(|agent| agent.team.as_deref() == Some(team))
            .map(|agent| (agent.name.clone(), agent.pane_id.clone()))
            .collect();
        if members.is_empty() {
            return Err(Refusal::new(
                "team_not_found",
                format!("no live agent is tagged with team {team}"),
            ));
        }
        return Ok(Some(members));
    }
    if let Some(to) = cleaned(params.to.as_deref()) {
        if !valid_agent_name(to) {
            return Err(Refusal::new(
                "invalid_agent_name",
                INVALID_AGENT_NAME_MESSAGE,
            ));
        }
        let agent = agents(ctx)?
            .into_iter()
            .find(|agent| agent.name.as_deref() == Some(to))
            .ok_or_else(|| {
                Refusal::new("agent_not_found", format!("agent target {to} not found"))
            })?;
        return Ok(Some(vec![(agent.name, agent.pane_id)]));
    }
    Ok(None)
}

fn diff(ctx: &Ctx, params: PrDiffParams) -> Answer {
    let (dir, provider) = ready(&params.cwd)?;
    let pr = pr_info(&provider, params.branch.as_deref())?;
    let diff = pr_diff(
        &provider,
        Some(params.branch.as_deref().unwrap_or(&pr.head)),
    )?;
    let max_bytes = params.max_bytes.unwrap_or(config().diff_max_bytes) as usize;
    let (owner, recipients) = match named_recipients(ctx, &params)? {
        Some(recipients) => (None, recipients),
        None => {
            let (owner, _) = the_owner(
                resolve_owner(ctx, &provider, &dir, &pr.head),
                "pr_owner_unknown",
            )?;
            let recipients = recipients(&owner);
            (Some(owner_record(&owner, &pr.head)), recipients)
        }
    };
    let mut fenced = fence::diff_body(&pr, &diff, max_bytes, None);
    let mut diff_path = None;
    if fenced.truncated {
        // The pointer is only printed once the file it names exists.
        let path = save_diff(&pr, &fence::block(&diff))?;
        fenced = fence::diff_body(&pr, &diff, max_bytes, Some(&path));
        diff_path = Some(path.display().to_string());
    }
    let delivered = deliver(ctx, "pr.diff", &pr, &fenced.body, &recipients)?;
    Ok(ResponseResult::PrDiffSent {
        pr: Box::new(pr),
        owner,
        delivered,
        bytes: fenced.bytes,
        total_bytes: fenced.total_bytes,
        truncated: fenced.truncated,
        diff_path,
    })
}

/// The last bytes of a failed GitHub Actions check's log, when its link names
/// a run and `gh run view --log-failed` answers.
fn log_excerpt(provider: &Provider, check: &PrCheck) -> Option<String> {
    let (run, job) = gh::actions_job(&check.link)?;
    let mut args = vec!["run", "view", run.as_str()];
    if let Some(job) = job.as_deref() {
        args.extend(["--job", job]);
    }
    args.push("--log-failed");
    let output = provider.gh(&args, MAX_LOG_BYTES).ok()?;
    output
        .exited_with(0)
        .then(|| fence::excerpt(&String::from_utf8_lossy(&output.stdout)))
}

/// The failed checks, the first few with the tail of their log.
fn failed_checks<'a>(provider: &Provider, checks: &'a [PrCheck]) -> Vec<FailedCheck<'a>> {
    checks
        .iter()
        .filter(|check| matches!(check.bucket, PrCheckBucket::Fail | PrCheckBucket::Cancel))
        .enumerate()
        .map(|(index, check)| FailedCheck {
            check,
            excerpt: (index < fence::MAX_EXCERPT_CHECKS)
                .then(|| log_excerpt(provider, check))
                .flatten(),
        })
        .collect()
}

/// Routes the failed checks of `pr` to the owner; a green pull request
/// delivers nothing.
fn route_failed(
    ctx: &Ctx,
    request: &str,
    provider: &Provider,
    dir: &Path,
    pr: &PrInfo,
    checks: &[PrCheck],
) -> Result<(Vec<String>, Vec<PrDelivery>), Refusal> {
    let failed = failed_checks(provider, checks);
    if failed.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let (owner, _) = the_owner(
        resolve_owner(ctx, provider, dir, &pr.head),
        "pr_owner_unknown",
    )?;
    let body = fence::checks_body(pr, checks.len(), &failed);
    let delivered = deliver(ctx, request, pr, &body, &recipients(&owner))?;
    Ok((
        failed
            .iter()
            .map(|failed| failed.check.name.clone())
            .collect(),
        delivered,
    ))
}

fn route(ctx: &Ctx, params: PrRouteParams) -> Answer {
    let (dir, provider) = ready(&params.cwd)?;
    let pr = pr_info(&provider, params.branch.as_deref())?;
    let checks = pr_checks(
        &provider,
        Some(params.branch.as_deref().unwrap_or(&pr.head)),
    )?;
    let (failing, delivered) = route_failed(ctx, "pr.route", &provider, &dir, &pr, &checks)?;
    Ok(ResponseResult::PrRouted {
        pr: Box::new(pr),
        failing,
        delivered,
    })
}

fn checks(ctx: &Ctx, params: PrChecksParams) -> Answer {
    let (dir, provider) = ready(&params.cwd)?;
    let pr = pr_info(&provider, params.branch.as_deref())?;
    let config = config();
    let poll = Duration::from_millis(config.effective_checks_poll_ms()).max(MIN_POLL);
    let timeout_ms = params
        .timeout_ms
        .unwrap_or(config.effective_checks_timeout_ms());
    let deadline = (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
    let mut checks = pr_checks(
        &provider,
        Some(params.branch.as_deref().unwrap_or(&pr.head)),
    )?;
    if params.watch {
        while fence::rollup(&checks) == Some(PrCheckBucket::Pending) {
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining == Some(Duration::ZERO) {
                let pending: Vec<&str> = checks
                    .iter()
                    .filter(|check| check.bucket == PrCheckBucket::Pending)
                    .map(|check| check.name.as_str())
                    .collect();
                return Err(Refusal::new(
                    "pr_checks_timeout",
                    format!(
                        "checks still pending after {timeout_ms}ms: {}",
                        pending.join(", ")
                    ),
                ));
            }
            std::thread::sleep(remaining.map_or(poll, |remaining| poll.min(remaining)));
            checks = pr_checks(
                &provider,
                Some(params.branch.as_deref().unwrap_or(&pr.head)),
            )?;
        }
    }
    let bucket = fence::rollup(&checks);
    let delivered = if params.watch && bucket.is_some_and(fence::blocks_merge) {
        route_failed(ctx, "pr.checks", &provider, &dir, &pr, &checks)?.1
    } else {
        Vec::new()
    };
    let failing: Vec<String> = checks
        .iter()
        .filter(|check| matches!(check.bucket, PrCheckBucket::Fail | PrCheckBucket::Cancel))
        .map(|check| check.name.clone())
        .collect();
    Ok(ResponseResult::PrChecks {
        pr: Box::new(pr),
        checks,
        bucket,
        failing,
        delivered,
    })
}

/// The agents that own the branch and are working or blocked right now, by
/// name. Nobody owning the branch is nobody to wait for; several possible
/// owners are checked like one, so a merge never lands under an agent that
/// is mid-edit on the branch.
fn busy_owners(
    ctx: &Ctx,
    provider: &Provider,
    dir: &Path,
    branch: &str,
) -> Result<Vec<String>, Refusal> {
    let (pane_ids, agents): (Vec<String>, Vec<AgentInfo>) =
        match resolve_owner(ctx, provider, dir, branch) {
            Resolved::Owner(owner, agents) => (
                recipients(&owner)
                    .into_iter()
                    .map(|(_, pane_id)| pane_id)
                    .collect(),
                agents,
            ),
            Resolved::Nobody(_) => return Ok(Vec::new()),
            Resolved::Refused(refusal, agents) => match refusal.code {
                "ambiguous_target" => (
                    refusal
                        .candidates
                        .iter()
                        .map(|candidate| candidate.pane_id.clone())
                        .collect(),
                    agents,
                ),
                _ => return Err(refusal),
            },
        };
    let mut pane_ids = pane_ids;
    pane_ids.sort_unstable();
    Ok(agents
        .iter()
        .filter(|agent| pane_ids.contains(&agent.pane_id))
        .filter(|agent| {
            matches!(
                agent.agent_status,
                AgentStatus::Working | AgentStatus::Blocked
            )
        })
        .map(|agent| {
            format!(
                "{} ({})",
                agent.name.clone().unwrap_or_else(|| agent.pane_id.clone()),
                match agent.agent_status {
                    AgentStatus::Working => "working",
                    _ => "blocked",
                }
            )
        })
        .collect())
}

fn merge(ctx: &Ctx, params: PrMergeParams) -> Answer {
    let (dir, provider) = ready(&params.cwd)?;
    let pr = pr_info(&provider, params.branch.as_deref())?;
    let checks = pr_checks(
        &provider,
        Some(params.branch.as_deref().unwrap_or(&pr.head)),
    )?;
    if !params.auto && fence::rollup(&checks).is_some_and(fence::blocks_merge) {
        let names = |buckets: &[PrCheckBucket]| -> Vec<String> {
            checks
                .iter()
                .filter(|check| buckets.contains(&check.bucket))
                .map(|check| check.name.clone())
                .collect()
        };
        let mut parts = Vec::new();
        let failed = names(&[PrCheckBucket::Fail, PrCheckBucket::Cancel]);
        if !failed.is_empty() {
            parts.push(format!("failed: {}", failed.join(", ")));
        }
        let pending = names(&[PrCheckBucket::Pending]);
        if !pending.is_empty() {
            parts.push(format!("pending: {}", pending.join(", ")));
        }
        return Err(Refusal::new(
            "pr_checks_not_green",
            format!(
                "pull request #{} is not green ({}); wait for the checks or pass --auto to merge once they pass",
                pr.number,
                parts.join("; ")
            ),
        ));
    }
    let busy = busy_owners(ctx, &provider, &dir, &pr.head)?;
    if !busy.is_empty() {
        return Err(Refusal::new(
            "pr_owner_busy",
            format!(
                "the owner of {} is working or blocked ({}); let it settle or stop it before merging",
                pr.head,
                busy.join(", ")
            ),
        ));
    }
    let mut args = vec!["pr", "merge", pr.head.as_str()];
    if params.squash {
        args.push("--squash");
    }
    if params.merge {
        args.push("--merge");
    }
    if params.rebase {
        args.push("--rebase");
    }
    if params.auto {
        args.push("--auto");
    }
    if params.delete_branch {
        args.push("--delete-branch");
    }
    let output = provider
        .gh(&args, MAX_JSON_BYTES)
        .map_err(|e| not_found(e, Some(&pr.head)))?;
    if !output.exited_with(0) {
        return Err(Refusal::new(
            "pr_failed",
            format!("`gh pr merge` failed ({})", output.stderr_quote()),
        ));
    }
    Ok(ResponseResult::PrMerged {
        pr: Box::new(pr),
        auto: params.auto,
        delete_branch: params.delete_branch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `gh` call takes the branch as a bare word, so a value that reads as
    /// one of `gh`'s own options must be refused before it reaches the command.
    #[test]
    fn a_branch_that_would_read_as_a_gh_option_is_refused() {
        for branch in [
            "--web",
            "--watch",
            "--fail-fast",
            "-R",
            "--repo",
            "--jq",
            "--template",
            "-Rowner/other",
            " --web ",
        ] {
            let refusal = named_branch(Some(branch)).expect_err(branch);
            assert_eq!(refusal.code, "invalid_params", "{branch:?}");
            assert!(
                refusal.message.contains("is not a valid Git branch name"),
                "{branch:?}: {}",
                refusal.message
            );
        }
        for branch in ["feature/x", "fix-1", "a", "  release  "] {
            let named = named_branch(Some(branch)).unwrap();
            assert_eq!(named, Some(branch.trim()), "{branch:?}");
        }
        assert_eq!(named_branch(None).unwrap(), None);
        assert_eq!(named_branch(Some("  ")).unwrap(), None);
    }
}
