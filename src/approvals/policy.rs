//! The per-kind approval policy: what `[approvals.policy.<kind>]` says about
//! a dialog class, and whether Orbix may answer it without a human.
//!
//! Evaluation is pure. `evaluate` turns a classified dialog into a verdict
//! with the rule that produced it, so the audit journal can name the rule;
//! `auto_answer` adds the `[approvals] auto_answer` switch. A dialog without a
//! class is never answered automatically, whatever the tables say.

use crate::approvals::classes::{self, DialogClass};
use crate::config::ApprovalsConfig;

/// What the policy says about one dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Answer with the kind's "yes" keys.
    Allow { rule: String },
    /// Answer with the kind's "no" keys.
    Deny { rule: String },
    /// Leave the agent blocked for the human.
    Ask,
}

impl Verdict {
    /// The config rule that produced this verdict, like
    /// `approvals.policy.claude.allow[bash:git]`.
    pub(crate) fn rule(&self) -> Option<&str> {
        match self {
            Self::Allow { rule } | Self::Deny { rule } => Some(rule),
            Self::Ask => None,
        }
    }
}

/// The verdict for a classified dialog of `kind` under `config`.
///
/// `deny` wins over `allow`, a list entry wins over the table default, and a
/// kind without a table asks. A `None` class asks: only a dialog the catalog
/// recognised with confidence can be answered from a policy.
pub(crate) fn evaluate(
    config: &ApprovalsConfig,
    kind: Option<&str>,
    class: Option<&DialogClass>,
) -> Verdict {
    let Some(class) = class else {
        return Verdict::Ask;
    };
    let kind = kind.map(str::trim).map(str::to_ascii_lowercase);
    let Some(kind) = kind.as_deref() else {
        return Verdict::Ask;
    };
    let Some(policy) = config.kind_policy(kind) else {
        return Verdict::Ask;
    };
    let prefix = format!("approvals.policy.{kind}.");
    for (list, rules) in [("deny", &policy.deny), ("allow", &policy.allow)] {
        if let Some(rule) = rules.iter().find(|rule| classes::rule_matches(rule, class)) {
            return match list {
                "deny" => Verdict::Deny {
                    rule: format!("{prefix}deny[{}]", rule.trim()),
                },
                _ => Verdict::Allow {
                    rule: format!("{prefix}allow[{}]", rule.trim()),
                },
            };
        }
    }
    match policy.default {
        crate::config::ApprovalsDefault::Ask => Verdict::Ask,
        crate::config::ApprovalsDefault::Allow => Verdict::Allow {
            rule: format!("{prefix}default"),
        },
        crate::config::ApprovalsDefault::Deny => Verdict::Deny {
            rule: format!("{prefix}default"),
        },
    }
}

/// Whether Orbix answers `verdict` itself: `auto_answer` is on and the verdict
/// is not `Ask`.
pub(crate) fn auto_answers(config: &ApprovalsConfig, verdict: &Verdict) -> bool {
    config.auto_answer && !matches!(verdict, Verdict::Ask)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a whole config document, so the tables sit where users write them.
    fn config(document: &str) -> ApprovalsConfig {
        toml::from_str::<crate::config::Config>(document)
            .unwrap()
            .approvals
    }

    fn verdict(config: &ApprovalsConfig, kind: Option<&str>, class: Option<&str>) -> Verdict {
        evaluate(
            config,
            kind,
            class.map(|id| DialogClass::new(id, "")).as_ref(),
        )
    }

    #[test]
    fn an_unclassified_dialog_always_asks() {
        let config = config(
            "[approvals]\nauto_answer = true\n[approvals.policy.claude]\ndefault = \"allow\"\nallow = [\"bash\"]\n",
        );
        assert_eq!(verdict(&config, Some("claude"), None), Verdict::Ask);
        // Neither does a kind without a table.
        let git = DialogClass::new("bash:git", "");
        assert_eq!(evaluate(&config, Some("pi"), Some(&git)), Verdict::Ask);
        assert_eq!(evaluate(&config, None, Some(&git)), Verdict::Ask);
        assert!(
            !auto_answers(&config, &Verdict::Ask),
            "auto_answer never answers Ask"
        );
    }

    #[test]
    fn deny_wins_then_allow_then_the_default() {
        let config = config(
            "[approvals.policy.claude]\nallow = [\"bash:git\", \"edit\"]\ndeny = [\"bash:rm\", \"web\"]\ndefault = \"deny\"\n[approvals.policy.Codex]\nallow = [\"trust-folder\"]\n",
        );
        assert_eq!(
            verdict(&config, Some("claude"), Some("bash:git")),
            Verdict::Allow {
                rule: "approvals.policy.claude.allow[bash:git]".into()
            }
        );
        assert_eq!(
            verdict(&config, Some("Claude"), Some("edit")),
            Verdict::Allow {
                rule: "approvals.policy.claude.allow[edit]".into()
            },
            "the kind label is matched case-insensitively"
        );
        assert_eq!(
            verdict(&config, Some("claude"), Some("bash:rm")),
            Verdict::Deny {
                rule: "approvals.policy.claude.deny[bash:rm]".into()
            }
        );
        assert_eq!(
            verdict(&config, Some("claude"), Some("web")),
            Verdict::Deny {
                rule: "approvals.policy.claude.deny[web]".into()
            }
        );
        assert_eq!(
            verdict(&config, Some("claude"), Some("mcp")),
            Verdict::Deny {
                rule: "approvals.policy.claude.default".into()
            }
        );
        assert_eq!(
            verdict(&config, Some("codex"), Some("trust-folder")),
            // The rule id names the kind canonically, however the table was spelled.
            Verdict::Allow {
                rule: "approvals.policy.codex.allow[trust-folder]".into()
            }
        );
        assert_eq!(verdict(&config, Some("codex"), Some("other")), Verdict::Ask);
    }

    #[test]
    fn a_family_rule_covers_every_class_in_it_and_bad_rules_never_match() {
        let config = config("[approvals.policy.claude]\nallow = [\"bash\"]\ndeny = [\"\"]\n");
        assert_eq!(
            verdict(&config, Some("claude"), Some("bash:cargo")),
            Verdict::Allow {
                rule: "approvals.policy.claude.allow[bash]".into()
            },
            "{config:?}"
        );
        assert!(matches!(
            verdict(&config, Some("claude"), Some("edit")),
            Verdict::Ask
        ));
        assert!(matches!(
            verdict(&config, Some("claude"), Some("bash:git")),
            Verdict::Allow { .. }
        ));
    }

    #[test]
    fn auto_answer_requires_the_switch_and_a_verdict() {
        let asking = config("[approvals.policy.claude]\nallow = [\"edit\"]\n");
        let answering = config("[approvals]\nauto_answer = true\n[approvals.policy.claude]\nallow = [\"edit\"]\ndefault = \"deny\"\n");
        let allow = verdict(&asking, Some("claude"), Some("edit"));
        assert!(
            matches!(allow, Verdict::Allow { .. }),
            "{asking:?} -> {allow:?}"
        );
        assert!(!auto_answers(&asking, &allow), "off by default");
        assert!(auto_answers(&answering, &allow));
        assert!(auto_answers(
            &answering,
            &verdict(&answering, Some("claude"), Some("web"))
        ));
        assert!(!auto_answers(
            &answering,
            &verdict(&answering, Some("claude"), None)
        ));
        assert_eq!(allow.rule(), Some("approvals.policy.claude.allow[edit]"));
        assert_eq!(Verdict::Ask.rule(), None);
    }
}
