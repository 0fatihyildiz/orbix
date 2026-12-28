//! Who a request is from and what that allows. A client presents a token
//! (`auth`, set by the CLI from `ORBIX_TOKEN`) or states its pane in the request
//! envelope (`caller_pane_id`, from `ORBIX_PANE_ID`) or in the method's own
//! `caller_pane_id`/`from_pane_id` parameter; a token wins over a pane, and the
//! envelope wins over the parameter. The caller's grant set must contain the
//! grant the method's class requires, and a token must stay inside its
//! workspace or team scope. A request that names neither is the user and may do
//! anything: the operating-system account is the trust boundary, and grants
//! only contain agents that identify themselves.

use crate::api::schema::Method;
use crate::security::audit::Actor;
use crate::security::grants::Grants;
use crate::security::tokens::AuthToken;
use crate::security::Security;

const ENVELOPE_PANE_KEY: &str = "\"caller_pane_id\"";
const ENVELOPE_AUTH_KEY: &str = "\"auth\"";
const ENVELOPE_PID_KEY: &str = "\"caller_pid\"";
// `caller_relay_device` is read only beside `caller_relay`, so it needs no key
// of its own: a line that states a device without a relay is the plain user.
const ENVELOPE_RELAY_KEY: &str = "\"caller_relay\"";

/// Envelope fields every request may carry besides `id`, `method`, and `params`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct RequestContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pane_id: Option<String>,
    /// The pid of the process that sent the request, stated by a client inside a
    /// pane: the app believes it only for a process that stands in the pane's
    /// foreground process group as a direct child of the pane's shell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// Set by `orbix relay serve` and `orbix relay link` when they run a
    /// phone's command: the relay's id, so the journal records the request as
    /// the `relay` actor. Believed only on a connection the kernel says is a
    /// relay process (the api layer drops it everywhere else, see
    /// [`Self::without_relay`]); a label only, that grants nothing, and a
    /// pane or token caller keeps its narrower identity whatever this says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_relay: Option<String>,
    /// The paired device the relay acted for, beside `caller_relay`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_relay_device: Option<String>,
}

impl RequestContext {
    /// Reads the envelope fields from a request line. The line has already been
    /// decoded as a `Request`, which ignores them, so they are parsed separately
    /// and only when the line mentions one of the keys.
    pub fn from_line(line: &str) -> Self {
        if !line.contains(ENVELOPE_PANE_KEY)
            && !line.contains(ENVELOPE_PID_KEY)
            && !line.contains(ENVELOPE_AUTH_KEY)
            && !line.contains(ENVELOPE_RELAY_KEY)
        {
            return Self::default();
        }
        serde_json::from_str::<Envelope>(line)
            .map(Into::into)
            .unwrap_or_default()
    }

    /// The `relay` actor a request with no pane and no token is journaled as,
    /// when it states a relay; `None` for the plain user.
    pub(crate) fn relay_actor(&self) -> Option<Actor> {
        let relay = self.caller_relay.as_deref()?;
        Some(Actor::Relay {
            relay: relay.to_owned(),
            device: self.caller_relay_device.clone().unwrap_or_default(),
        })
    }

    /// The same context with both relay labels dropped: for a request that did
    /// not come from a relay process. Anyone may write the fields, so they are
    /// kept only where the kernel named the connection's peer as this program
    /// running the relay; everywhere else the request is who it otherwise is.
    pub(crate) fn without_relay(mut self) -> Self {
        self.caller_relay = None;
        self.caller_relay_device = None;
        self
    }
}

#[derive(serde::Deserialize, Default)]
struct Envelope {
    #[serde(default)]
    caller_pane_id: Option<String>,
    #[serde(default)]
    caller_pid: Option<u32>,
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    caller_relay: Option<String>,
    #[serde(default)]
    caller_relay_device: Option<String>,
}

impl From<Envelope> for RequestContext {
    fn from(envelope: Envelope) -> Self {
        Self {
            caller_pane_id: envelope.caller_pane_id,
            caller_pid: envelope.caller_pid,
            auth: envelope.auth,
            caller_relay: envelope.caller_relay,
            caller_relay_device: envelope.caller_relay_device,
        }
    }
}

/// Who a request is answered for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    Pane { pane_id: String, grants: Grants },
    Token(AuthToken),
}

impl Caller {
    pub(crate) fn grants(&self) -> &Grants {
        match self {
            Caller::Pane { grants, .. } => grants,
            Caller::Token(token) => &token.grants,
        }
    }

    /// `pane <id>` or `token <id>`, for messages.
    pub(crate) fn describe(&self) -> String {
        match self {
            Caller::Pane { pane_id, .. } => format!("pane {pane_id}"),
            Caller::Token(token) => format!("token {}", token.id),
        }
    }

    pub(crate) fn actor(&self, security: &Security) -> Actor {
        match self {
            Caller::Pane { pane_id, .. } => Actor::Pane {
                agent: security.registry().agent_of(pane_id),
                pane_id: pane_id.clone(),
            },
            Caller::Token(token) => Actor::Token {
                token_id: token.id.clone(),
            },
        }
    }
}

/// Resolves the pane caller: the envelope's pane, else the method's own
/// parameter. A pane the registry does not know is unrestricted.
pub(crate) fn resolve(
    security: &Security,
    context: &RequestContext,
    method: &Method,
) -> Option<Caller> {
    let pane_id = context
        .caller_pane_id
        .as_deref()
        .or_else(|| param_caller_pane_id(method))?;
    Some(Caller::Pane {
        pane_id: pane_id.to_owned(),
        grants: security.registry().grants_of(pane_id),
    })
}

/// The method's own caller parameter, if it has one.
pub(crate) fn param_caller_pane_id(method: &Method) -> Option<&str> {
    match method {
        Method::PaneSplit(params) => params.caller_pane_id.as_deref(),
        Method::TabCreate(params) => params.caller_pane_id.as_deref(),
        Method::WorkspaceCreate(params) => params.caller_pane_id.as_deref(),
        Method::WorktreeCreate(params) => params.caller_pane_id.as_deref(),
        Method::WorktreeOpen(params) => params.caller_pane_id.as_deref(),
        Method::AgentSpawn(params) => params.caller_pane_id.as_deref(),
        Method::AgentInbox(params) => params.caller_pane_id.as_deref(),
        Method::AgentMailTake(params) => params.caller_pane_id.as_deref(),
        Method::OrchestrateRun(params) => params.caller_pane_id.as_deref(),
        Method::OrchestrateFanout(params) => params.caller_pane_id.as_deref(),
        Method::PaneCurrent(params) => params.caller_pane_id.as_deref(),
        Method::AgentSend(params) => params.from_pane_id.as_deref(),
        Method::AgentBroadcast(params) => params.from_pane_id.as_deref(),
        Method::TaskClaim(params) => params.caller_pane_id.as_deref(),
        Method::TaskDone(params) => params.caller_pane_id.as_deref(),
        Method::TaskRelease(params) => params.caller_pane_id.as_deref(),
        Method::ReserveCreate(params) => params.caller_pane_id.as_deref(),
        Method::ReserveRelease(params) => params.caller_pane_id.as_deref(),
        _ => None,
    }
}

/// A message may not state who sent it: `from_user` or a `sender_kind` in the
/// request is refused, because the sender is derived from the authenticated
/// caller. Nothing is stored or sent for a refused request.
pub(crate) fn validate_message_origin(method: &Method) -> Result<(), String> {
    let states_origin = match method {
        Method::AgentSend(params) => params.from_user.is_some() || params.sender_kind.is_some(),
        Method::AgentBroadcast(params) => {
            params.from_user.is_some() || params.sender_kind.is_some()
        }
        _ => false,
    };
    if states_origin {
        return Err(format!(
            "{} must not state its sender; it is derived from the caller",
            crate::api::api_method_name(method)
        ));
    }
    Ok(())
}

/// Records in a message request that the api layer authenticated a token, as
/// `token:<id>`: only the api layer knows that, so only it can say so. A pane
/// caller needs no stamp; the app reads the agent from the caller pane itself.
pub(crate) fn stamp_sender_kind(method: &mut Method, caller: Option<&Caller>) {
    let kind = match caller {
        Some(Caller::Token(token)) => format!("token:{}", token.id),
        _ => return,
    };
    match method {
        Method::AgentSend(params) => params.sender_kind = Some(kind),
        Method::AgentBroadcast(params) => params.sender_kind = Some(kind),
        _ => {}
    }
}

/// Writes the resolved pane into every caller parameter the method has, so the
/// app inherits grants from the pane the api layer checked, whichever way the
/// client spelled it. A token names no pane and writes nothing.
pub(crate) fn stamp(method: &mut Method, caller: Option<&Caller>, caller_pid: Option<u32>) {
    let Some(Caller::Pane { pane_id, .. }) = caller else {
        return;
    };
    let caller = Some(pane_id.clone());
    match method {
        Method::PaneSplit(params) => params.caller_pane_id = caller,
        Method::TabCreate(params) => params.caller_pane_id = caller,
        Method::WorkspaceCreate(params) => params.caller_pane_id = caller,
        Method::WorktreeCreate(params) => params.caller_pane_id = caller,
        Method::WorktreeOpen(params) => params.caller_pane_id = caller,
        Method::AgentSpawn(params) => params.caller_pane_id = caller,
        Method::AgentInbox(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::AgentMailTake(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::OrchestrateRun(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::OrchestrateFanout(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::PaneCurrent(params) => params.caller_pane_id = caller,
        Method::AgentSend(params) => {
            params.from_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::AgentBroadcast(params) => {
            params.from_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::TaskClaim(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::TaskDone(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::TaskRelease(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::ReserveCreate(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        Method::ReserveRelease(params) => {
            params.caller_pane_id = caller.clone();
            params.caller_pid = caller_pid;
        }
        _ => {}
    }
}

/// Whether `caller` may run `method`: the grant its class requires, then for a
/// token the workspace and team it is scoped to.
pub(crate) fn check(caller: &Caller, method: &Method) -> Result<(), String> {
    let required = method.class().grant;
    if !caller.grants().contains(required) {
        return Err(format!(
            "{} lacks grant {} for {}",
            caller.describe(),
            required.as_str(),
            crate::api::api_method_name(method)
        ));
    }
    check_scope(caller, method)
}

/// A token pinned to a workspace or team may only touch that workspace or team.
/// A request that names neither is allowed unless it would create a workspace,
/// tab, or worktree outside the scope; `agent.send` to an agent by name is
/// refused for a team-scoped token because the recipient's team is unknown here.
/// A token has no pane, so the per-pane mail spool and inbox, which are read by
/// the caller's pane, are refused to it whatever it states as that pane.
fn check_scope(caller: &Caller, method: &Method) -> Result<(), String> {
    let Caller::Token(token) = caller else {
        return Ok(());
    };
    let name = crate::api::api_method_name(method);
    if matches!(name, "agent.mail_take" | "agent.inbox") {
        return Err(format!(
            "token {} has no pane; {name} reads the mail of the caller's pane",
            token.id
        ));
    }
    let params = params_of(method);
    if let Some(workspace) = &token.workspace_id {
        match named_workspace(&params) {
            Some(named) if named != workspace.as_str() => {
                return Err(format!(
                    "token {} is scoped to workspace {workspace}; {name} names workspace {named}",
                    token.id
                ))
            }
            Some(_) => {}
            None if creates_a_workspace(name) => {
                return Err(format!(
                    "token {} is scoped to workspace {workspace}; {name} would act outside it",
                    token.id
                ))
            }
            None => {}
        }
    }
    if let Some(team) = &token.team {
        if let Some(named) = params.get("team").and_then(serde_json::Value::as_str) {
            if named != team {
                return Err(format!(
                    "token {} is scoped to team {team}; {name} names team {named}",
                    token.id
                ));
            }
        }
        if name == "agent.send"
            && (params["team"] != serde_json::Value::Bool(true)
                || params["to"].as_str() != Some(team.as_str()))
        {
            return Err(format!(
                "token {id} is scoped to team {team}; address the team with agent send {team} <text> --team",
                id = token.id
            ));
        }
        // Content a `pr.*` method delivers reaches an agent the way `agent.send`
        // does: only the token's own team, named by `team` (stamped when the
        // request named none) and never a single other agent through `to`.
        if delivers_content(name, &params) {
            let unnamed = name == "pr.diff" && params["team"].is_null() && params["to"].is_null();
            let narrowed = params["team"].as_str() == Some(team.as_str()) || unnamed;
            if !narrowed {
                return Err(format!(
                    "token {id} is scoped to team {team}; {name} would deliver pull request content outside it",
                    id = token.id
                ));
            }
        }
    }
    Ok(())
}

/// Narrows a team-scoped token's request to its team when the request names none.
pub(crate) fn stamp_scope(method: &mut Method, caller: &Caller) {
    let Caller::Token(token) = caller else {
        return;
    };
    let Some(team) = &token.team else {
        return;
    };
    match method {
        Method::AgentSpawn(params) => params.team.get_or_insert_with(|| team.clone()),
        Method::AgentBroadcast(params) => params.team.get_or_insert_with(|| team.clone()),
        Method::AgentTag(params) => params.team.get_or_insert_with(|| team.clone()),
        Method::OrchestrateRun(params) => params.team.get_or_insert_with(|| team.clone()),
        Method::PrDiff(params) => params.team.get_or_insert_with(|| team.clone()),
        _ => return,
    };
}

/// The `pr.*` methods that submit pull request content to an agent: the team
/// scope of a token applies to them as it does to `agent.send`.
fn delivers_content(name: &str, params: &serde_json::Value) -> bool {
    match name {
        "pr.diff" | "pr.route" => true,
        "pr.checks" => params["watch"] == serde_json::Value::Bool(true),
        _ => false,
    }
}

/// Methods that would create a workspace, tab, or worktree somewhere the
/// request does not name.
fn creates_a_workspace(name: &str) -> bool {
    matches!(
        name,
        "workspace.create" | "tab.create" | "worktree.create" | "worktree.open"
    )
}

fn params_of(method: &Method) -> serde_json::Value {
    serde_json::to_value(method)
        .ok()
        .and_then(|value| value.get("params").cloned())
        .unwrap_or_default()
}

/// The workspace a request names: its `workspace_id`, or the workspace prefix of
/// a pane, tab, or target id such as `w1-2`, `w1:p2`, `w1:t1`, or `t_w1_1`.
fn named_workspace(params: &serde_json::Value) -> Option<String> {
    if let Some(workspace) = params
        .get("workspace_id")
        .and_then(serde_json::Value::as_str)
    {
        return Some(workspace.to_owned());
    }
    ["pane_id", "target_pane_id", "pane", "tab_id", "target"]
        .into_iter()
        .filter_map(|key| params.get(key).and_then(serde_json::Value::as_str))
        .find_map(workspace_of_id)
}

fn workspace_of_id(id: &str) -> Option<String> {
    let rest = match id.strip_prefix("t_w") {
        // `t_w4_2`: a tab by raw number.
        Some(rest) => rest,
        None => id.strip_prefix('w')?,
    };
    let end = rest.find(['-', ':', '_'])?;
    Some(format!("w{}", &rest[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::operations::samples::sample_request;
    use crate::api::schema::Request;
    use crate::security::grants::Grant;

    fn context(caller_pane_id: Option<&str>) -> RequestContext {
        RequestContext {
            caller_pane_id: caller_pane_id.map(str::to_owned),
            ..Default::default()
        }
    }

    fn token(grants: &[Grant], workspace_id: Option<&str>, team: Option<&str>) -> Caller {
        Caller::Token(AuthToken {
            id: "tabc".into(),
            grants: Grants::from_iter(grants.iter().copied()),
            workspace_id: workspace_id.map(str::to_owned),
            team: team.map(str::to_owned),
        })
    }

    #[test]
    fn a_stated_relay_names_the_actor_of_a_plain_user_request() {
        let line = r#"{"id":"1","method":"approvals.answer","params":{"target":"w1:p1","answer":"yes"},"caller_relay":"r-1","caller_relay_device":"d-1"}"#;
        let context = RequestContext::from_line(line);
        assert_eq!(
            context.relay_actor(),
            Some(Actor::Relay {
                relay: "r-1".into(),
                device: "d-1".into()
            })
        );
        // A relay without a device is still the relay; a device without a
        // relay is nothing; the plain user has neither.
        let context = RequestContext::from_line(
            r#"{"id":"1","method":"ping","params":{},"caller_relay":"r-1"}"#,
        );
        assert_eq!(
            context.relay_actor(),
            Some(Actor::Relay {
                relay: "r-1".into(),
                device: String::new()
            })
        );
        assert_eq!(
            RequestContext::from_line(
                r#"{"id":"1","method":"ping","params":{},"caller_relay_device":"d-1"}"#
            )
            .relay_actor(),
            None
        );
        assert_eq!(RequestContext::default().relay_actor(), None);
    }

    #[test]
    fn a_context_that_is_not_the_relay_loses_both_labels_and_nothing_else() {
        let context = RequestContext::from_line(
            r#"{"id":"1","method":"ping","params":{},"caller_pane_id":"w1-2","caller_pid":42,"caller_relay":"r-1","caller_relay_device":"d-1"}"#,
        );
        assert_eq!(
            context.clone().without_relay(),
            RequestContext {
                caller_pane_id: Some("w1-2".into()),
                caller_pid: Some(42),
                auth: None,
                caller_relay: None,
                caller_relay_device: None,
            }
        );
        assert_eq!(context.clone().without_relay().relay_actor(), None);
        // The context it was taken from keeps its labels.
        assert_eq!(context.caller_relay.as_deref(), Some("r-1"));
        assert_eq!(
            RequestContext::default().without_relay(),
            RequestContext::default()
        );
    }

    #[test]
    fn envelope_fields_are_read_only_when_present() {
        assert_eq!(
            RequestContext::from_line(r#"{"id":"1","method":"ping","params":{}}"#),
            RequestContext::default()
        );
        assert_eq!(
            RequestContext::from_line(
                r#"{"id":"1","method":"ping","params":{},"caller_pane_id":"w1-2","auth":"orbix_t1_x"}"#
            ),
            RequestContext {
                caller_pane_id: Some("w1-2".into()),
                caller_pid: None,
                auth: Some("orbix_t1_x".into()),
                ..Default::default()
            }
        );
        // A parameter that merely mentions the key is not an envelope field.
        assert_eq!(
            RequestContext::from_line(
                r#"{"id":"1","method":"pane.current","params":{"caller_pane_id":"w1-3"}}"#
            ),
            RequestContext::default()
        );
        assert_eq!(
            RequestContext::from_line(r#"{"id":"1","method":"pane.current","params":{z"#),
            RequestContext::default()
        );
        assert_eq!(
            serde_json::to_value(context(Some("w1-2"))).unwrap(),
            serde_json::json!({"caller_pane_id": "w1-2"})
        );
    }

    #[test]
    fn the_envelope_wins_over_the_parameter_and_the_parameter_is_stamped() {
        let security = Security::detached();
        let mut request = Request {
            id: "sample".into(),
            method: Method::PaneCurrent(crate::api::schema::PaneCurrentParams {
                caller_pane_id: Some("sample".into()),
            }),
        };
        let resolved = resolve(&security, &RequestContext::default(), &request.method).unwrap();
        assert_eq!(resolved.describe(), "pane sample");
        assert!(resolved.grants().is_all());
        let resolved = resolve(&security, &context(Some("w9-9")), &request.method).unwrap();
        assert_eq!(resolved.describe(), "pane w9-9");
        assert_eq!(
            resolved.actor(&security),
            Actor::Pane {
                pane_id: "w9-9".into(),
                agent: None
            }
        );

        let pane = Caller::Pane {
            pane_id: "w7-1".into(),
            grants: Grants::all(),
        };
        stamp(&mut request.method, Some(&pane), None);
        {
            let Method::PaneCurrent(params) = &request.method else {
                panic!()
            };
            assert_eq!(params.caller_pane_id.as_deref(), Some("w7-1"));
        }
        // A token names no pane and writes nothing.
        stamp(
            &mut request.method,
            Some(&token(&[Grant::Read], None, None)),
            None,
        );
        let Method::PaneCurrent(params) = &request.method else {
            panic!()
        };
        assert_eq!(params.caller_pane_id.as_deref(), Some("w7-1"));

        let mut send = sample_request("agent.send");
        stamp(&mut send.method, Some(&pane), None);
        let Method::AgentSend(params) = &send.method else {
            panic!()
        };
        assert_eq!(params.from_pane_id.as_deref(), Some("w7-1"));

        let mut untouched = sample_request("agent.rename");
        let before = format!("{untouched:?}");
        stamp(&mut untouched.method, None, None);
        assert_eq!(format!("{untouched:?}"), before);
    }

    #[test]
    fn a_caller_without_the_required_grant_is_denied_with_the_method_named() {
        let request = sample_request("server.stop");
        let pane = Caller::Pane {
            pane_id: "w1-2".into(),
            grants: Grants::from_iter([Grant::Read]),
        };
        assert_eq!(
            check(&pane, &request.method).unwrap_err(),
            "pane w1-2 lacks grant manage for server.stop"
        );
        assert!(check(&pane, &sample_request("pane.list").method).is_ok());
        let token = token(&[Grant::Read], None, None);
        assert_eq!(
            check(&token, &request.method).unwrap_err(),
            "token tabc lacks grant manage for server.stop"
        );
        assert_eq!(
            token.actor(&Security::detached()),
            Actor::Token {
                token_id: "tabc".into()
            }
        );
    }

    #[test]
    fn a_scoped_token_stays_inside_its_workspace_and_team() {
        let scoped = token(&[Grant::Read, Grant::Spawn], Some("w1"), None);
        assert!(check(&scoped, &sample_request("pane.list").method).is_ok());
        let mut pane_list = sample_request("pane.list");
        if let Method::PaneList(params) = &mut pane_list.method {
            params.workspace_id = Some("w2".into());
        }
        assert!(check(&scoped, &pane_list.method)
            .unwrap_err()
            .contains("scoped to workspace w1; pane.list names workspace w2"));
        let mut get = sample_request("pane.get");
        if let Method::PaneGet(target) = &mut get.method {
            target.pane_id = "w1-2".into();
        }
        assert!(check(&scoped, &get.method).is_ok());
        if let Method::PaneGet(target) = &mut get.method {
            target.pane_id = "w3:p2".into();
        }
        assert!(check(&scoped, &get.method)
            .unwrap_err()
            .contains("names workspace w3"));
        assert!(check(&scoped, &sample_request("workspace.create").method)
            .unwrap_err()
            .contains("workspace.create would act outside it"));
        assert!(check(&scoped, &sample_request("tab.create").method).is_err());
        assert!(check(&scoped, &sample_request("pane.split").method).is_ok());
        assert!(check(
            &token(&[Grant::Read, Grant::Spawn], None, None),
            &sample_request("tab.create").method
        )
        .is_ok());

        let team = token(
            &[Grant::Orchestrate, Grant::Spawn, Grant::Write],
            None,
            Some("backend"),
        );
        assert!(check(&team, &sample_request("agent.broadcast").method).is_ok());
        let mut broadcast = sample_request("agent.broadcast");
        if let Method::AgentBroadcast(params) = &mut broadcast.method {
            params.team = Some("frontend".into());
        }
        assert!(check(&team, &broadcast.method)
            .unwrap_err()
            .contains("names team frontend"));
        assert!(check(&team, &sample_request("agent.send").method)
            .unwrap_err()
            .contains("address the team"));
        let mut send = sample_request("agent.send");
        if let Method::AgentSend(params) = &mut send.method {
            params.team = true;
            params.to = "backend".into();
        }
        assert!(check(&team, &send.method).is_ok());

        let mut spawn = sample_request("agent.spawn");
        stamp_scope(&mut spawn.method, &team);
        let Method::AgentSpawn(params) = &spawn.method else {
            panic!()
        };
        assert_eq!(params.team.as_deref(), Some("backend"));
        assert_eq!(
            named_workspace(&serde_json::json!({"tab_id": "t_w4_2"})).as_deref(),
            Some("w4")
        );
        assert_eq!(
            named_workspace(&serde_json::json!({"target": "reviewer"})),
            None
        );
        assert_eq!(workspace_of_id("reviewer"), None);
    }

    #[test]
    fn a_team_token_delivers_pull_request_content_only_to_its_own_team() {
        let team = token(
            &[Grant::Read, Grant::Orchestrate, Grant::Manage],
            None,
            Some("backend"),
        );
        let mut diff = sample_request("pr.diff");
        assert!(
            check(&team, &diff.method).is_ok(),
            "no team named yet: it is stamped"
        );
        stamp_scope(&mut diff.method, &team);
        if let Method::PrDiff(params) = &mut diff.method {
            assert_eq!(params.team.as_deref(), Some("backend"));
            params.team = Some("frontend".into());
        }
        assert!(check(&team, &diff.method)
            .unwrap_err()
            .contains("names team frontend"));
        if let Method::PrDiff(params) = &mut diff.method {
            params.team = None;
            params.to = Some("reviewer".into());
        }
        assert!(check(&team, &diff.method)
            .unwrap_err()
            .contains("pr.diff would deliver pull request content outside it"));
        let route = sample_request("pr.route");
        assert!(check(&team, &route.method)
            .unwrap_err()
            .contains("pr.route would deliver pull request content outside it"));
        let mut watch = sample_request("pr.checks");
        assert!(check(&team, &watch.method).is_ok(), "a read without watch");
        if let Method::PrChecks(params) = &mut watch.method {
            params.watch = true;
        }
        assert!(check(&team, &watch.method).is_err());
        assert!(check(&team, &sample_request("pr.merge").method).is_ok());
        assert!(check(&team, &sample_request("pr.view").method).is_ok());
    }

    #[test]
    fn a_token_has_no_pane_and_cannot_read_a_pane_inbox_or_spool() {
        let reader = token(&[Grant::Read], None, None);
        let mut inbox = sample_request("agent.inbox");
        if let Method::AgentInbox(params) = &mut inbox.method {
            params.caller_pane_id = Some("w1:p2".into());
        }
        assert!(check(&reader, &inbox.method)
            .unwrap_err()
            .contains("token tabc has no pane; agent.inbox reads the mail of the caller's pane"));
        let mut take = sample_request("agent.mail_take");
        if let Method::AgentMailTake(params) = &mut take.method {
            params.caller_pane_id = Some("w1:p2".into());
            params.ack = true;
        }
        assert!(check(&reader, &take.method)
            .unwrap_err()
            .contains("agent.mail_take reads the mail of the caller's pane"));
        // A pane caller reads its own.
        let pane = Caller::Pane {
            pane_id: "w1:p2".into(),
            grants: Grants::from_iter([Grant::Read]),
        };
        assert!(check(&pane, &inbox.method).is_ok());
        assert!(check(&pane, &take.method).is_ok());
    }

    #[test]
    fn a_message_may_not_state_its_sender() {
        let mut send = sample_request("agent.send");
        assert!(validate_message_origin(&send.method).is_ok());
        if let Method::AgentSend(params) = &mut send.method {
            params.from_user = Some(true);
        }
        assert!(validate_message_origin(&send.method)
            .unwrap_err()
            .contains("agent.send"));
        if let Method::AgentSend(params) = &mut send.method {
            params.from_user = None;
            params.sender_kind = Some("user".into());
        }
        assert!(validate_message_origin(&send.method).is_err());
        let mut broadcast = sample_request("agent.broadcast");
        if let Method::AgentBroadcast(params) = &mut broadcast.method {
            params.sender_kind = Some("token:t1".into());
        }
        assert!(validate_message_origin(&broadcast.method).is_err());
        assert!(validate_message_origin(&sample_request("agent.inbox").method).is_ok());
    }

    #[test]
    fn the_sender_kind_is_stamped_from_the_authenticated_caller() {
        let pane = Caller::Pane {
            pane_id: "w7-1".into(),
            grants: Grants::all(),
        };
        let mut send = sample_request("agent.send");
        stamp_sender_kind(&mut send.method, Some(&pane));
        let Method::AgentSend(params) = &send.method else {
            panic!()
        };
        assert_eq!(
            params.sender_kind, None,
            "a pane is read from the caller pane, not stamped"
        );
        let mut send = sample_request("agent.send");
        stamp_sender_kind(&mut send.method, Some(&token(&[Grant::Write], None, None)));
        assert_eq!(
            params_of(&send.method)["sender_kind"],
            serde_json::json!("token:tabc")
        );
        let mut broadcast = sample_request("agent.broadcast");
        stamp_sender_kind(
            &mut broadcast.method,
            Some(&token(&[Grant::Orchestrate], None, None)),
        );
        let Method::AgentBroadcast(params) = &broadcast.method else {
            panic!()
        };
        assert_eq!(params.sender_kind.as_deref(), Some("token:tabc"));
        let mut send = sample_request("agent.send");
        stamp_sender_kind(&mut send.method, None);
        let Method::AgentSend(params) = &send.method else {
            panic!()
        };
        assert_eq!(
            params.sender_kind, None,
            "the human is derived, not stamped"
        );
    }
}
