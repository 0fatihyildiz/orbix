//! The five grants an api request can require. Every method needs exactly one
//! (see `classify`); a caller is allowed when its grant set contains it. The
//! order of the variants is the order every serialized set uses.

use serde::{Deserialize, Serialize};

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    /// List, read, and observe: `*.list`, `*.get`, `pane.read`, `agent.read`,
    /// `events.*`, `agent.inbox`, and the agent state reports panes send.
    Read,
    /// Type into panes the caller did not create: `agent.prompt`, `agent.send_keys`,
    /// `pane.send_text`, `pane.send_keys`, `pane.send_input`, `pane.resume`.
    Write,
    /// Create panes: `agent.start`, `agent.spawn`, `pane.split`, `tab.create`,
    /// `workspace.create`, `worktree.create`, `worktree.open`, `plugin.pane.open`.
    Spawn,
    /// Drive several agents at once: `orchestrate.*`, `agent.broadcast`, `agent.tag`,
    /// and the pull request methods that deliver to an agent (`pr.create`,
    /// `pr.assign`, `pr.diff`, `pr.route`, `pr.checks` with `watch`).
    Orchestrate,
    /// Change or end what others made: close, move, and resize panes, rename and
    /// release agents, remove worktrees, manage plugins and integrations,
    /// `server.stop`, `record.start|stop`, `token.*`, and `pr.merge`.
    Manage,
}

impl Grant {
    pub const ALL: [Grant; 5] = [
        Grant::Read,
        Grant::Write,
        Grant::Spawn,
        Grant::Orchestrate,
        Grant::Manage,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Grant::Read => "read",
            Grant::Write => "write",
            Grant::Spawn => "spawn",
            Grant::Orchestrate => "orchestrate",
            Grant::Manage => "manage",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Grant> {
        let name = name.trim();
        Grant::ALL.into_iter().find(|grant| grant.as_str() == name)
    }
}

/// A set of grants, always sorted in [`Grant::ALL`] order so two equal sets
/// serialize identically.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(from = "Vec<Grant>", into = "Vec<Grant>")]
pub struct Grants(Vec<Grant>);

impl From<Vec<Grant>> for Grants {
    fn from(grants: Vec<Grant>) -> Self {
        Self::from_iter(grants)
    }
}

impl From<Grants> for Vec<Grant> {
    fn from(grants: Grants) -> Self {
        grants.0
    }
}

impl Grants {
    pub fn all() -> Self {
        Self(Grant::ALL.to_vec())
    }

    pub fn from_iter(grants: impl IntoIterator<Item = Grant>) -> Self {
        let mut set = grants.into_iter().collect::<Vec<_>>();
        set.sort_unstable();
        set.dedup();
        Self(set)
    }

    /// Parses a comma-separated list such as `read,write`; unknown names are
    /// returned with their position so the CLI can report them.
    pub fn parse_list(raw: &str) -> Result<Self, String> {
        let mut grants = Vec::new();
        for name in raw.split(',') {
            let grant = Grant::parse(name)
                .ok_or_else(|| format!("unknown grant '{}'; expected a comma-separated list of read, write, spawn, orchestrate, manage", name.trim()))?;
            grants.push(grant);
        }
        if grants.is_empty() {
            return Err(
                "grants must name at least one of read, write, spawn, orchestrate, manage".into(),
            );
        }
        Ok(Self::from_iter(grants))
    }

    pub fn contains(&self, grant: Grant) -> bool {
        self.0.contains(&grant)
    }

    pub fn without(&self, grant: Grant) -> Self {
        Self::from_iter(self.0.iter().copied().filter(|held| *held != grant))
    }

    /// Every grant in `self` is also in `other`.
    pub fn is_subset_of(&self, other: &Grants) -> bool {
        self.0.iter().all(|grant| other.contains(*grant))
    }

    pub fn is_all(&self) -> bool {
        self.0.len() == Grant::ALL.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Display for Grants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return f.write_str("none");
        }
        let mut first = true;
        for grant in &self.0 {
            if !first {
                f.write_str(", ")?;
            }
            first = false;
            f.write_str(grant.as_str())?;
        }
        Ok(())
    }
}

/// Grants of every pane a pane-context caller created, keyed by public pane id,
/// plus the agent name of each pane the journal names as an actor. A pane with
/// no entry is unrestricted, which is every pane made from the TUI or from a
/// CLI run outside any pane. Entries are dropped once their terminal is gone.
#[derive(Clone, Default)]
pub(crate) struct GrantRegistry {
    inner: std::sync::Arc<std::sync::RwLock<RegistryState>>,
}

#[derive(Default)]
struct RegistryState {
    /// Restricted panes: public pane id → terminal id and grants.
    restricted: std::collections::HashMap<String, (String, Grants)>,
    /// Agent names for the journal: public pane id → terminal id and name.
    agents: std::collections::HashMap<String, (String, String)>,
}

impl GrantRegistry {
    /// The pane's grants; every grant when the pane is unrestricted.
    pub(crate) fn grants_of(&self, pane_id: &str) -> Grants {
        self.read()
            .restricted
            .get(pane_id)
            .map(|(_, grants)| grants.clone())
            .unwrap_or_else(Grants::all)
    }

    pub(crate) fn agent_of(&self, pane_id: &str) -> Option<String> {
        self.read()
            .agents
            .get(pane_id)
            .map(|(_, agent)| agent.clone())
    }

    /// Records a restricted pane. Unrestricted panes get no entry.
    pub(crate) fn register(&self, pane_id: &str, terminal_id: &str, grants: &Grants) {
        if grants.is_all() {
            return;
        }
        self.write()
            .restricted
            .insert(pane_id.to_owned(), (terminal_id.to_owned(), grants.clone()));
    }

    /// A pane that moved keeps its grants under its new public id as well; the
    /// environment of the process inside it still names the old one.
    pub(crate) fn copy(&self, from: &str, to: &str, terminal_id: &str) {
        let mut state = self.write();
        let Some((_, grants)) = state.restricted.get(from) else {
            return;
        };
        let grants = grants.clone();
        state
            .restricted
            .insert(to.to_owned(), (terminal_id.to_owned(), grants));
    }

    /// Forgets entries whose terminal no longer exists.
    pub(crate) fn retain_live(&self, mut live: impl FnMut(&str) -> bool) {
        let mut state = self.write();
        state
            .restricted
            .retain(|_, (terminal_id, _)| live(terminal_id));
        state.agents.retain(|_, (terminal_id, _)| live(terminal_id));
    }

    /// Names the agent running in a pane, or forgets it with `None`.
    pub(crate) fn set_agent(&self, pane_id: &str, terminal_id: &str, agent: Option<&str>) {
        let mut state = self.write();
        match agent {
            Some(agent) => {
                state.agents.insert(
                    pane_id.to_owned(),
                    (terminal_id.to_owned(), agent.to_owned()),
                );
            }
            None => {
                state.agents.remove(pane_id);
            }
        }
    }

    /// Grants for a pane created by `caller`: the creator's grants without
    /// `manage`, narrowed to `requested` when given. A creator without pane
    /// context is the user, who may give any grants. `Err` returns the requested
    /// set when it asks for a grant the creator may not give.
    pub(crate) fn child_grants(
        &self,
        caller: Option<&str>,
        requested: Option<&Grants>,
    ) -> Result<Grants, Grants> {
        let inherited = match caller {
            Some(caller) => self.grants_of(caller).without(Grant::Manage),
            None => Grants::all(),
        };
        match requested {
            None => Ok(inherited),
            Some(requested) if requested.is_subset_of(&inherited) => Ok(requested.clone()),
            Some(requested) => Err(requested.clone()),
        }
    }
}

impl GrantRegistry {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, RegistryState> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, RegistryState> {
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_with(caller: &str, grants: &[Grant]) -> GrantRegistry {
        let registry = GrantRegistry::default();
        registry.register(caller, "term_1", &Grants::from_iter(grants.iter().copied()));
        registry
    }

    #[test]
    fn a_child_inherits_its_creators_grants_without_manage() {
        let registry = registry_with("w1-1", &[Grant::Read, Grant::Write, Grant::Manage]);
        assert_eq!(
            registry.child_grants(Some("w1-1"), None).unwrap(),
            Grants::from_iter([Grant::Read, Grant::Write])
        );
        assert_eq!(
            registry
                .child_grants(Some("w1-1"), Some(&Grants::from_iter([Grant::Write])))
                .unwrap(),
            Grants::from_iter([Grant::Write])
        );
        let escalation = registry
            .child_grants(
                Some("w1-1"),
                Some(&Grants::from_iter([Grant::Read, Grant::Spawn])),
            )
            .unwrap_err();
        assert_eq!(escalation, Grants::from_iter([Grant::Read, Grant::Spawn]));
    }

    #[test]
    fn a_user_creator_may_give_any_grants() {
        let registry = GrantRegistry::default();
        assert!(registry.child_grants(None, None).unwrap().is_all());
        assert_eq!(
            registry
                .child_grants(None, Some(&Grants::from_iter([Grant::Manage])))
                .unwrap(),
            Grants::from_iter([Grant::Manage])
        );
        // A pane the registry does not know is unrestricted.
        assert!(registry.grants_of("w9-9").is_all());
        assert_eq!(
            registry.child_grants(Some("w9-9"), None).unwrap(),
            Grants::all().without(Grant::Manage)
        );
    }

    #[test]
    fn entries_follow_their_terminal() {
        let registry = GrantRegistry::default();
        // Registering an unrestricted pane records nothing.
        registry.register("w1-2", "term_1", &Grants::all());
        assert!(registry.grants_of("w1-2").is_all());
        registry.register("w1-2", "term_1", &Grants::from_iter([Grant::Read]));
        registry.register("w1-2", "term_2", &Grants::from_iter([Grant::Write]));
        registry.set_agent("w1-2", "term_2", Some("reviewer"));
        assert_eq!(
            registry.grants_of("w1-2"),
            Grants::from_iter([Grant::Write])
        );
        assert_eq!(registry.agent_of("w1-2").as_deref(), Some("reviewer"));
        registry.copy("w1-2", "w2-1", "term_2");
        assert_eq!(
            registry.grants_of("w2-1"),
            Grants::from_iter([Grant::Write])
        );
        registry.retain_live(|terminal_id| terminal_id == "term_2");
        assert_eq!(
            registry.grants_of("w1-2"),
            Grants::from_iter([Grant::Write])
        );
        assert_eq!(registry.agent_of("w1-2").as_deref(), Some("reviewer"));
        registry.retain_live(|terminal_id| terminal_id == "term_3");
        assert!(registry.grants_of("w1-2").is_all());
        assert!(registry.grants_of("w2-1").is_all());
        assert_eq!(registry.agent_of("w1-2"), None);
        registry.set_agent("w1-3", "term_3", Some("worker"));
        registry.set_agent("w1-3", "term_3", None);
        assert_eq!(registry.agent_of("w1-3"), None);
    }

    #[test]
    fn grants_serialize_in_canonical_order() {
        let grants = Grants::from_iter([Grant::Manage, Grant::Read, Grant::Read, Grant::Write]);
        assert_eq!(
            serde_json::to_value(&grants).unwrap(),
            serde_json::json!(["read", "write", "manage"])
        );
        assert_eq!(
            serde_json::from_value::<Grants>(serde_json::json!(["write", "read"])).unwrap(),
            grants.without(Grant::Manage)
        );
        assert!(grants.contains(Grant::Read));
        assert!(!grants.contains(Grant::Spawn));
        assert!(grants.without(Grant::Manage).is_subset_of(&grants));
        assert!(!grants.is_subset_of(&grants.without(Grant::Manage)));
        assert!(Grants::all().is_all());
        assert_eq!(Grants::default(), Grants::from_iter([]));
        assert_eq!(grants.to_string(), "read, write, manage");
        assert_eq!(Grants::default().to_string(), "none");
    }

    #[test]
    fn grant_lists_parse_strictly() {
        assert_eq!(
            Grants::parse_list("read, write").unwrap(),
            Grants::from_iter([Grant::Read, Grant::Write])
        );
        assert_eq!(
            Grants::parse_list("manage").unwrap(),
            Grants::from_iter([Grant::Manage])
        );
        let error = Grants::parse_list("read,admin").unwrap_err();
        assert!(error.contains("'admin'"), "{error}");
        assert!(Grants::parse_list("").is_err());
        assert_eq!(Grant::parse("spawn"), Some(Grant::Spawn));
        assert_eq!(Grant::parse("Spawn"), None);
        assert_eq!(Grant::Read.as_str(), "read");
    }
}
