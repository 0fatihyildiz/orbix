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
