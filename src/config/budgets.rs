//! The `[budgets]` table: the default `--max-cost` of every run, spawned agent,
//! and night that names none.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct BudgetsConfig {
    /// US dollars a task may spend before Orbix stops it, when the command
    /// names no `--max-cost`. `0` (the default) means no budget.
    pub default_max_cost: f64,
}

impl Default for BudgetsConfig {
    fn default() -> Self {
        Self {
            default_max_cost: 0.0,
        }
    }
}

impl BudgetsConfig {
    /// The default limit in micro-dollars; `None` when there is none.
    pub(crate) fn default_max_cost_micros(&self) -> i64 {
        if self.default_max_cost.is_finite() && self.default_max_cost > 0.0 {
            (self.default_max_cost * 1_000_000.0).round() as i64
        } else {
            0
        }
    }

    /// What is wrong with the `[budgets]` table, if anything.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.default_max_cost.is_nan() || self.default_max_cost < 0.0 {
            problems.push(format!(
                "budgets.default_max_cost must be 0 (no budget) or a positive dollar amount (got {}); ignoring it",
                self.default_max_cost
            ));
        }
        if self.default_max_cost.is_infinite() {
            problems.push(
                "budgets.default_max_cost must be a finite dollar amount; ignoring it".to_string(),
            );
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_max_cost_reads_a_number_and_zero_means_none() {
        assert_eq!(BudgetsConfig::default().default_max_cost_micros(), 0);
        let config: BudgetsConfig = toml::from_str("default_max_cost = 1.5\n").unwrap();
        assert_eq!(config.default_max_cost_micros(), 1_500_000);
        assert_eq!(config.diagnostics(), Vec::<String>::new());
        let negative: BudgetsConfig = toml::from_str("default_max_cost = -1\n").unwrap();
        assert_eq!(negative.default_max_cost_micros(), 0);
        assert_eq!(negative.diagnostics().len(), 1);
    }
}
