//! Who a request is from and what that allows. A client states its caller in
//! the request envelope (`caller_pane_id`, set by the CLI from `ORBIX_PANE_ID`)
//! or in the method's own `caller_pane_id`/`from_pane_id` parameter; the
//! envelope wins. The caller's grant set, looked up in the registry, must
//! contain the grant the method's class requires. A request that names no pane
//! is the user and may do anything: the operating-system account is the trust
//! boundary, and grants only contain agents that identify themselves.

use crate::api::schema::Method;
use crate::security::grants::Grants;
use crate::security::Security;

/// Envelope fields every request may carry besides `id`, `method`, and `params`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct RequestContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
}

impl RequestContext {
    /// Reads the envelope fields from a request line. The line has already been
    /// decoded as a `Request`, which ignores them, so they are parsed separately
    /// and only when the line mentions one of the keys.
    pub fn from_line(line: &str) -> Self {
        if !line.contains("\"caller_pane_id\"") && !line.contains("\"auth\"") {
            return Self::default();
        }
        serde_json::from_str::<Envelope>(line)
            .map(Into::into)
            .unwrap_or_default()
    }
}

#[derive(serde::Deserialize, Default)]
struct Envelope {
    #[serde(default)]
    caller_pane_id: Option<String>,
    #[serde(default)]
    auth: Option<String>,
}

impl From<Envelope> for RequestContext {
    fn from(envelope: Envelope) -> Self {
        Self {
            caller_pane_id: envelope.caller_pane_id,
            auth: envelope.auth,
        }
    }
}

/// The pane a request comes from, when it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caller {
    pub pane_id: String,
    pub grants: Grants,
}

/// Resolves the caller: the envelope's pane, else the method's own parameter. A
/// pane the registry does not know is unrestricted.
pub(crate) fn resolve(
    security: &Security,
    context: &RequestContext,
    method: &Method,
) -> Option<Caller> {
    let pane_id = context
        .caller_pane_id
        .as_deref()
        .or_else(|| param_caller_pane_id(method))?;
    Some(Caller {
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
        Method::OrchestrateRun(params) => params.caller_pane_id.as_deref(),
        Method::PaneCurrent(params) => params.caller_pane_id.as_deref(),
        Method::AgentSend(params) => params.from_pane_id.as_deref(),
        Method::AgentBroadcast(params) => params.from_pane_id.as_deref(),
        _ => None,
    }
}

/// Writes the resolved caller into every caller parameter the method has, so
/// the app inherits grants from the pane the api layer checked, whichever way
/// the client spelled it.
pub(crate) fn stamp(method: &mut Method, caller: Option<&str>) {
    let caller = caller.map(str::to_owned);
    match method {
        Method::PaneSplit(params) => params.caller_pane_id = caller,
        Method::TabCreate(params) => params.caller_pane_id = caller,
        Method::WorkspaceCreate(params) => params.caller_pane_id = caller,
        Method::WorktreeCreate(params) => params.caller_pane_id = caller,
        Method::WorktreeOpen(params) => params.caller_pane_id = caller,
        Method::AgentSpawn(params) => params.caller_pane_id = caller,
        Method::AgentInbox(params) => params.caller_pane_id = caller,
        Method::OrchestrateRun(params) => params.caller_pane_id = caller,
        Method::PaneCurrent(params) => params.caller_pane_id = caller,
        Method::AgentSend(params) => params.from_pane_id = caller,
        Method::AgentBroadcast(params) => params.from_pane_id = caller,
        _ => {}
    }
}

/// Whether `caller` may run `method`, and the error response when it may not.
pub(crate) fn check(caller: &Caller, method: &Method) -> Result<(), String> {
    let required = method.class().grant;
    if caller.grants.contains(required) {
        return Ok(());
    }
    Err(format!(
        "pane {} lacks grant {} for {}",
        caller.pane_id,
        required.as_str(),
        crate::api::api_method_name(method)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::operations::samples::sample_request;
    use crate::api::schema::Request;

    fn caller(line: &str) -> RequestContext {
        RequestContext::from_line(line)
    }

    #[test]
    fn envelope_fields_are_read_only_when_present() {
        assert_eq!(
            caller(r#"{"id":"1","method":"ping","params":{}}"#),
            RequestContext::default()
        );
        assert_eq!(
            caller(
                r#"{"id":"1","method":"ping","params":{},"caller_pane_id":"w1-2","auth":"orbix_a_b"}"#
            ),
            RequestContext {
                caller_pane_id: Some("w1-2".into()),
                auth: Some("orbix_a_b".into())
            }
        );
        // A parameter that merely mentions the key is not an envelope field.
        assert_eq!(
            caller(r#"{"id":"1","method":"pane.current","params":{"caller_pane_id":"w1-3"}}"#),
            RequestContext::default()
        );
        assert_eq!(
            caller(r#"{"id":"1","method":"pane.current","params":{z"#),
            RequestContext::default()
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
        assert_eq!(resolved.pane_id, "sample");
        assert!(resolved.grants.is_all());
        let resolved = resolve(
            &security,
            &RequestContext {
                caller_pane_id: Some("w9-9".into()),
                auth: None,
            },
            &request.method,
        )
        .unwrap();
        assert_eq!(resolved.pane_id, "w9-9");

        stamp(&mut request.method, Some("w7-1"));
        let Method::PaneCurrent(params) = &request.method else {
            panic!()
        };
        assert_eq!(params.caller_pane_id.as_deref(), Some("w7-1"));

        let mut send = sample_request("agent.send");
        stamp(&mut send.method, Some("w7-1"));
        let Method::AgentSend(params) = &send.method else {
            panic!()
        };
        assert_eq!(params.from_pane_id.as_deref(), Some("w7-1"));

        let mut untouched = sample_request("agent.rename");
        let before = format!("{untouched:?}");
        stamp(&mut untouched.method, Some("w7-1"));
        assert_eq!(format!("{untouched:?}"), before);
    }

    #[test]
    fn a_caller_without_the_required_grant_is_denied_with_the_method_named() {
        let request = sample_request("server.stop");
        let caller = Caller {
            pane_id: "w1-2".into(),
            grants: Grants::from_iter([crate::security::grants::Grant::Read]),
        };
        let error = check(&caller, &request.method).unwrap_err();
        assert_eq!(error, "pane w1-2 lacks grant manage for server.stop");
        assert!(check(&caller, &sample_request("pane.list").method).is_ok());
        let unrestricted = Caller {
            pane_id: "w1-2".into(),
            grants: Grants::all(),
        };
        assert!(check(&unrestricted, &request.method).is_ok());
    }
}
