//! The `[approvals]` table: the per-kind approval policy and whether Orbix
//! answers a matching dialog itself instead of waiting for a keypress.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What happens to a classified dialog that no `allow` or `deny` rule names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalsDefault {
    /// Leave the agent blocked for the human.
    #[default]
    Ask,
    /// Answer with the kind's "yes" keys.
    Allow,
    /// Answer with the kind's "no" keys.
    Deny,
}

/// `[approvals.policy.<kind>]`: what to do with each dialog class of one kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct ApprovalsKindPolicy {
    /// Classes answered with the kind's "yes" keys: `bash:git`, or the family
    /// alone (`bash`) for every class in it.
    pub allow: Vec<String>,
    /// Classes answered with the kind's "no" keys. A class in both lists is
    /// denied.
    pub deny: Vec<String>,
    /// The verdict for a classified dialog neither list names.
    pub default: ApprovalsDefault,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct ApprovalsConfig {
    /// Answer a blocked agent's dialog from `[approvals.policy.<kind>]` as soon
    /// as it appears, instead of leaving it for the inbox. Only a dialog the
    /// catalog classifies with confidence is ever answered; everything else
    /// stays blocked. Every answer is one audit-journal line naming the rule.
    pub auto_answer: bool,
    /// Per-kind policy tables keyed by agent kind, like `[approvals.policy.claude]`.
    pub policy: BTreeMap<String, ApprovalsKindPolicy>,
}

impl ApprovalsConfig {
    /// The policy table of one agent kind, by its label, matched case-insensitively.
    pub(crate) fn kind_policy(&self, kind: &str) -> Option<&ApprovalsKindPolicy> {
        let kind = kind.trim();
        self.policy
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(kind))
            .map(|(_, policy)| policy)
    }

    /// What is wrong with the `[approvals]` table, in table order. A bad rule
    /// or an unknown kind is reported and then ignored, so one typo cannot
    /// widen what the policy answers.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (kind, policy) in &self.policy {
            let label = kind.trim().to_ascii_lowercase();
            if !known_kind(&label) {
                problems.push(format!(
                    "approvals.policy.{kind}: unknown agent kind; ignoring the table"
                ));
                continue;
            }
            if crate::approvals::classes(Some(kind.as_str())).is_empty() {
                problems.push(format!(
                    "approvals.policy.{kind}: {kind} has no dialog classes yet; the table never matches"
                ));
            }
            for (list, rules) in [("allow", &policy.allow), ("deny", &policy.deny)] {
                for rule in rules {
                    if !crate::approvals::classes::valid_rule(rule) {
                        problems.push(format!(
                            "approvals.policy.{kind}.{list} entry {rule:?} is not a class like \"bash:git\" or a family like \"edit\"; ignoring it"
                        ));
                    }
                }
            }
        }
        problems
    }
}

fn known_kind(label: &str) -> bool {
    crate::detect::Agent::ALL
        .iter()
        .any(|agent| crate::detect::agent_label(*agent) == label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approvals_default_to_asking_and_policy_tables_are_optional() {
        let config: ApprovalsConfig = toml::from_str("").unwrap();
        assert!(!config.auto_answer);
        assert!(config.policy.is_empty());
        assert!(config.diagnostics().is_empty());
    }

    #[test]
    fn policy_tables_parse_and_bad_entries_are_reported() {
        // A whole document: the table lives at `[approvals.policy.<kind>]`.
        let config: ApprovalsConfig = toml::from_str::<crate::config::Config>(
            "onboarding = false\n[approvals]\nauto_answer = true\n[approvals.policy.claude]\nallow = [\"bash:git\", \"edit\"]\ndeny = [\"web\"]\ndefault = \"deny\"\n[approvals.policy.Codex]\nallow = [\"trust-folder\"]\n[approvals.policy.pi]\nallow = [\"anything\"]\n[approvals.policy.nobody]\nallow = [\"x\"]\n[approvals.policy.gemini]\nallow = [\"Bash:Git\", \"a b\", \"\"]\n",
        )
        .unwrap()
        .approvals;
        assert!(config.auto_answer);
        let claude = config.kind_policy("claude").unwrap();
        assert_eq!(claude.allow, ["bash:git", "edit"]);
        assert_eq!(claude.deny, ["web"]);
        assert_eq!(claude.default, ApprovalsDefault::Deny);
        // Keys match case-insensitively.
        assert!(config
            .kind_policy("CODEX")
            .is_some_and(|policy| policy.default == ApprovalsDefault::Ask));
        let diagnostics = config.diagnostics();
        // Tables are visited in key order; uppercase sorts first.
        assert_eq!(
            diagnostics,
            [
                "approvals.policy.gemini: gemini has no dialog classes yet; the table never matches",
                "approvals.policy.gemini.allow entry \"Bash:Git\" is not a class like \"bash:git\" or a family like \"edit\"; ignoring it",
                "approvals.policy.gemini.allow entry \"a b\" is not a class like \"bash:git\" or a family like \"edit\"; ignoring it",
                "approvals.policy.gemini.allow entry \"\" is not a class like \"bash:git\" or a family like \"edit\"; ignoring it",
                "approvals.policy.nobody: unknown agent kind; ignoring the table",
                "approvals.policy.pi: pi has no dialog classes yet; the table never matches",
            ]
        );
    }
}
