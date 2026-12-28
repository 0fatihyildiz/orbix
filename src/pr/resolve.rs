//! Who owns a branch, and the repository the branch belongs to. The owner is
//! the agent `pr assign` named for the branch; else the one agent whose pane
//! works in a checkout of the branch; else the one team whose agents work in
//! the repository; else nobody. Two agents in one checkout, or two teams in
//! one repository, are ambiguous rather than a guess.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::api::schema::{AgentStatus, ManagedBy};
use crate::pr::provider::{Provider, ProviderError};

/// One checkout of the repository, from `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkout {
    pub(crate) path: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) detached: bool,
    pub(crate) prunable: bool,
    /// Who created the checkout, from Orbix's worktree registry; `user` for
    /// every checkout Orbix did not create.
    pub(crate) managed_by: ManagedBy,
}

/// One live agent pane, as the owner rules see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) name: Option<String>,
    pub(crate) team: Option<String>,
    pub(crate) pane_id: String,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) status: AgentStatus,
}

/// The repository a working directory belongs to: its key (the git common
/// directory, as the task lists key it) and every checkout it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repository {
    pub(crate) key: String,
    pub(crate) checkouts: Vec<Checkout>,
}

/// The agent that owns a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    /// `pr.assign` named the agent, which is live: its pane.
    Assigned { agent: String, pane_id: String },
    /// The agent works in this checkout of the branch.
    Worktree {
        agent: String,
        pane_id: String,
        checkout: Checkout,
    },
    /// Every live member of the team that works in the repository, by pane.
    Team {
        team: String,
        members: Vec<(String, String)>,
    },
}

/// Why no owner could be named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnerError {
    /// Nobody: nothing is delivered.
    Unknown(String),
    /// Several candidates; the pane ids are listed so the caller can pick one
    /// with `pr assign`.
    Ambiguous {
        message: String,
        candidates: Vec<String>,
    },
}

/// Why the repository of a working directory could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RepositoryError {
    /// The directory is not inside a Git work tree.
    NotGitWorktree,
    /// `git` could not list the checkouts.
    Provider(ProviderError),
}

impl From<ProviderError> for RepositoryError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

/// The repository of `cwd`: its key from Git's metadata, and its checkouts
/// from `git worktree list --porcelain` with Orbix's registry record for each.
pub(crate) fn repository(provider: &Provider, cwd: &Path) -> Result<Repository, RepositoryError> {
    let Some(space) = crate::workspace::git_space_metadata(cwd) else {
        return Err(RepositoryError::NotGitWorktree);
    };
    let output = provider.git(&["worktree", "list", "--porcelain"])?;
    if !output.exited_with(0) {
        return Err(ProviderError::Failed(format!(
            "`git worktree list --porcelain` failed in {} ({})",
            cwd.display(),
            output.stderr_quote()
        ))
        .into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let registry =
        crate::persist::worktree_registry::load(&crate::persist::worktree_registry::default_path());
    let checkouts = crate::worktree::parse_worktree_list_porcelain(&text)
        .into_iter()
        .filter(|entry| !entry.is_bare)
        .map(|entry| {
            let path = crate::worktree::canonical_or_original(&entry.path);
            let managed_by = registry
                .iter()
                .find(|record| Path::new(&record.path) == path)
                .map_or(ManagedBy::User, |record| record.managed_by);
            Checkout {
                path,
                branch: entry.branch,
                detached: entry.is_detached,
                prunable: entry.is_prunable,
                managed_by,
            }
        })
        .collect();
    Ok(Repository {
        key: space.key,
        checkouts,
    })
}

/// The current branch of `cwd`, from Git's `HEAD`.
pub(crate) fn current_branch(cwd: &Path) -> Option<String> {
    crate::workspace::git_branch(cwd)
}

fn inside(path: &Option<PathBuf>, checkout: &Path) -> bool {
    path.as_deref().is_some_and(|cwd| cwd.starts_with(checkout))
}

fn canonical_cwd(cwd: Option<&str>) -> Option<PathBuf> {
    cwd.map(|cwd| crate::worktree::canonical_or_original(Path::new(cwd)))
}

impl Member {
    /// A live agent pane as `agent.list` reports it.
    pub(crate) fn new(
        name: Option<&str>,
        team: Option<&str>,
        pane_id: &str,
        cwd: Option<&str>,
        status: AgentStatus,
    ) -> Self {
        Self {
            name: name.map(str::to_owned),
            team: team.map(str::to_owned),
            pane_id: pane_id.to_owned(),
            cwd: canonical_cwd(cwd),
            status,
        }
    }

    fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.pane_id.clone())
    }
}

/// The owner of `branch` among the live agents and the repository's checkouts.
pub(crate) fn resolve(
    branch: &str,
    assigned: Option<&str>,
    agents: &[Member],
    checkouts: &[Checkout],
) -> Result<Owner, OwnerError> {
    if let Some(agent) = assigned {
        return match agents
            .iter()
            .find(|member| member.name.as_deref() == Some(agent))
        {
            Some(member) => Ok(Owner::Assigned {
                agent: agent.to_owned(),
                pane_id: member.pane_id.clone(),
            }),
            None => Err(OwnerError::Unknown(format!(
                "branch {branch} is assigned to agent {agent}, which is not running"
            ))),
        };
    }
    let on_branch: Vec<&Member> = checkouts
        .iter()
        .filter(|checkout| !checkout.prunable && checkout.branch.as_deref() == Some(branch))
        .flat_map(|checkout| {
            agents
                .iter()
                .filter(move |member| inside(&member.cwd, &checkout.path))
        })
        .collect();
    match on_branch.as_slice() {
        [member] => {
            let checkout = checkouts
                .iter()
                .find(|checkout| {
                    !checkout.prunable
                        && checkout.branch.as_deref() == Some(branch)
                        && inside(&member.cwd, &checkout.path)
                })
                .cloned();
            return match checkout {
                Some(checkout) => Ok(Owner::Worktree {
                    agent: member.label(),
                    pane_id: member.pane_id.clone(),
                    checkout,
                }),
                None => Err(OwnerError::Unknown(format!(
                    "no checkout of branch {branch}"
                ))),
            };
        }
        [] => {}
        several => {
            return Err(OwnerError::Ambiguous {
                message: format!(
                    "{} agents work in a checkout of branch {branch}: {}; name one with pr assign",
                    several.len(),
                    several
                        .iter()
                        .map(|member| member.label())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                candidates: several
                    .iter()
                    .map(|member| member.pane_id.clone())
                    .collect(),
            });
        }
    }
    let mut teams: BTreeMap<&str, Vec<&Member>> = BTreeMap::new();
    for member in agents {
        let Some(team) = member.team.as_deref() else {
            continue;
        };
        if checkouts
            .iter()
            .any(|checkout| !checkout.prunable && inside(&member.cwd, &checkout.path))
        {
            teams.entry(team).or_default().push(member);
        }
    }
    match teams.len() {
        1 => {
            let (team, members) = teams.into_iter().next().expect("one team");
            Ok(Owner::Team {
                team: team.to_owned(),
                members: members
                    .into_iter()
                    .map(|member| (member.label(), member.pane_id.clone()))
                    .collect(),
            })
        }
        0 => Err(OwnerError::Unknown(format!(
            "no agent is assigned to branch {branch}, none works in a checkout of it, and no team works in this repository; name one with orbix pr assign {branch} <agent>"
        ))),
        _ => Err(OwnerError::Ambiguous {
            message: format!(
                "no agent works in a checkout of branch {branch} and several teams work in this repository ({}); name one with pr assign",
                teams.keys().copied().collect::<Vec<_>>().join(", ")
            ),
            candidates: teams
                .into_values()
                .flatten()
                .map(|member| member.pane_id.clone())
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(path: &str, branch: &str, managed_by: ManagedBy) -> Checkout {
        Checkout {
            path: PathBuf::from(path),
            branch: Some(branch.to_owned()),
            detached: false,
            prunable: false,
            managed_by,
        }
    }

    fn member(name: Option<&str>, team: Option<&str>, pane: &str, cwd: &str) -> Member {
        Member::new(name, team, pane, Some(cwd), AgentStatus::Idle)
    }

    #[test]
    fn an_assignment_wins_and_needs_a_live_agent() {
        let checkouts = vec![checkout("/repo", "main", ManagedBy::User)];
        let agents = vec![
            member(Some("lead"), None, "w1:p1", "/repo"),
            member(Some("worker"), None, "w1:p2", "/repo"),
        ];
        assert_eq!(
            resolve("feat", Some("worker"), &agents, &checkouts),
            Ok(Owner::Assigned {
                agent: "worker".into(),
                pane_id: "w1:p2".into()
            })
        );
        assert_eq!(
            resolve("feat", Some("ghost"), &agents, &checkouts),
            Err(OwnerError::Unknown(
                "branch feat is assigned to agent ghost, which is not running".into()
            ))
        );
    }

    #[test]
    fn the_agent_in_a_checkout_of_the_branch_owns_it() {
        let checkouts = [
            checkout("/repo", "main", ManagedBy::User),
            checkout("/wt/feat", "feat", ManagedBy::Orchestrate),
            checkout("/wt/gone", "old", ManagedBy::Orchestrate),
        ];
        let mut gone = checkouts[2].clone();
        gone.prunable = true;
        let checkouts = [checkouts[0].clone(), checkouts[1].clone(), gone];
        let agents = vec![
            member(Some("lead"), None, "w1:p1", "/repo"),
            Member::new(
                Some("fan-r1-1"),
                None,
                "w2:p1",
                Some("/wt/feat/src"),
                AgentStatus::Working,
            ),
        ];
        assert_eq!(
            resolve("feat", None, &agents, &checkouts),
            Ok(Owner::Worktree {
                agent: "fan-r1-1".into(),
                pane_id: "w2:p1".into(),
                checkout: checkouts[1].clone(),
            })
        );
        assert_eq!(
            resolve("main", None, &agents, &checkouts),
            Ok(Owner::Worktree {
                agent: "lead".into(),
                pane_id: "w1:p1".into(),
                checkout: checkouts[0].clone(),
            }),
            "the primary checkout counts like a linked one"
        );
        // Two agents in the checkout are a choice for the human.
        let agents = vec![
            member(Some("a"), None, "w1:p1", "/wt/feat"),
            member(None, None, "w1:p2", "/wt/feat/src"),
            member(Some("lead"), None, "w2:p1", "/repo"),
        ];
        assert_eq!(
            resolve("feat", None, &agents, &checkouts),
            Err(OwnerError::Ambiguous {
                message:
                    "2 agents work in a checkout of branch feat: a, w1:p2; name one with pr assign"
                        .into(),
                candidates: vec!["w1:p1".into(), "w1:p2".into()],
            })
        );
    }

    #[test]
    fn the_one_team_in_the_repository_owns_the_rest_and_two_teams_are_ambiguous() {
        let checkouts = vec![
            checkout("/repo", "main", ManagedBy::User),
            checkout("/wt/feat", "feat", ManagedBy::User),
        ];
        let agents = vec![
            member(Some("backend-1"), Some("backend"), "w1:p1", "/repo"),
            member(Some("backend-2"), Some("backend"), "w2:p1", "/wt/feat"),
            member(None, None, "w3:p1", "/repo"),
            member(Some("elsewhere"), Some("web"), "w4:p1", "/other-repo"),
        ];
        assert_eq!(
            resolve("teammates-branch", None, &agents, &checkouts),
            Ok(Owner::Team {
                team: "backend".into(),
                members: vec![
                    ("backend-1".into(), "w1:p1".into()),
                    ("backend-2".into(), "w2:p1".into()),
                ],
            }),
            "the team is the owner even though one member sits on another branch"
        );
        let agents = vec![
            member(Some("backend"), Some("backend"), "w1:p1", "/repo"),
            member(Some("frontend"), Some("frontend"), "w1:p2", "/repo"),
        ];
        assert_eq!(
            resolve("feat", None, &agents, &checkouts),
            Err(OwnerError::Ambiguous {
                message: "no agent works in a checkout of branch feat and several teams work in this repository (backend, frontend); name one with pr assign".into(),
                candidates: vec!["w1:p1".into(), "w1:p2".into()],
            })
        );
        assert_eq!(
            resolve("feat", None, &[], &checkouts),
            Err(OwnerError::Unknown(
                "no agent is assigned to branch feat, none works in a checkout of it, and no team works in this repository; name one with orbix pr assign feat <agent>".into()
            ))
        );
        assert_eq!(
            resolve(
                "feat",
                None,
                &[member(None, None, "w1:p1", "/repo")],
                &checkouts
            ),
            Err(OwnerError::Unknown(
                "no agent is assigned to branch feat, none works in a checkout of it, and no team works in this repository; name one with orbix pr assign feat <agent>".into()
            )),
            "an untagged agent is no team"
        );
    }
}
