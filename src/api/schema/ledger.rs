//! `ledger.add|list|summary`: the cost ledger over the api. The ledger itself
//! is `crate::ledger`; these are the request and response shapes. Costs are
//! decimal strings ([`crate::ledger::Usd`]) so no float rounding rides the wire.

use serde::{Deserialize, Serialize};

use crate::cli::projection::{self, Field, Input};
use crate::ledger::Usd;

crate::cli::projection::cli_params! {
    /// `ledger.add`: one manual cost entry.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct LedgerAddParams => LedgerAddProjection {
        /// US dollars this report adds, like `0.42`.
        pub cost: Usd => Field::new(Usd::ZERO).input(
            Input::value("cost", "USD", |slot: &mut Usd, value: &str| {
                *slot = Usd::parse(value).map_err(projection::ParseError::Usage)?;
                Ok(())
            })
            .required()
            .configure(|arg| arg.help("US dollars this report adds, like 0.42")),
        ),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tokens_in: Option<u64> => Field::new(None).input(
            Input::value("tokens-in", "N", parse_tokens).configure(|arg| arg.help("Input tokens this report adds")),
        ),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tokens_out: Option<u64> => Field::new(None).input(
            Input::value("tokens-out", "N", parse_tokens).configure(|arg| arg.help("Output tokens this report adds")),
        ),
        /// Agent kind, like `codex`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String> => Field::new(None).input(projection::optional_text("kind", "KIND")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String> => Field::new(None).input(projection::optional_text("model", "MODEL")),
        /// The task the spend belongs to: a team, a run id, or a night.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub task: Option<String> => Field::new(None).input(projection::optional_text("task", "TASK")),
        /// The pane the spend came from; its agent is recorded with the entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => Field::new(None).input(Input::value("pane", "ID", |slot, value| {
            *slot = Some(crate::cli::normalize_pane_id(value));
            Ok(())
        })),
        /// Short note, redacted; never a prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub note: Option<String> => Field::new(None).input(projection::optional_text("note", "TEXT").verbatim()),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct LedgerListParams => LedgerListProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub task: Option<String> => Field::new(None).input(projection::optional_text("task", "TASK")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => Field::new(None).input(Input::value("pane", "ID", |slot, value| {
            *slot = Some(crate::cli::normalize_pane_id(value));
            Ok(())
        })),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String> => Field::new(None).input(projection::optional_text("kind", "KIND")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String> => Field::new(None).input(projection::optional_text("model", "MODEL")),
        /// Entries from this date (`YYYY-MM-DD`) or timestamp (RFC 3339) on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub since: Option<String> => Field::new(None).input(projection::optional_text("since", "DATE").once()),
    }
}

/// What a summary groups by.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LedgerGroupBy {
    #[default]
    Task,
    Kind,
    Model,
    Day,
    Pane,
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct LedgerSummaryParams => LedgerSummaryProjection {
        #[serde(default)]
        pub by: LedgerGroupBy => Field::new(LedgerGroupBy::Task).input(
            Input::value("by", "GROUP", |slot, value| {
                *slot = projection::parse_choice(BY, "group", value)?;
                Ok(())
            }).configure(|arg| projection::choices(arg, BY).help("Group by task, kind, model, day, or pane")),
        ),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub since: Option<String> => Field::new(None).input(projection::optional_text("since", "DATE").once()),
    }
}

fn parse_tokens(slot: &mut Option<u64>, value: &str) -> Result<(), projection::ParseError> {
    *slot = Some(
        value
            .parse::<u64>()
            .map_err(|_| projection::ParseError::Usage(format!("invalid token count: {value}")))?,
    );
    Ok(())
}

const BY: &[projection::Choice<LedgerGroupBy>] = &[
    projection::Choice::new("task", LedgerGroupBy::Task),
    projection::Choice::new("kind", LedgerGroupBy::Kind),
    projection::Choice::new("model", LedgerGroupBy::Model),
    projection::Choice::new("day", LedgerGroupBy::Day),
    projection::Choice::new("pane", LedgerGroupBy::Pane),
];

/// One group's totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LedgerGroup {
    /// The group's key: a task, kind, model, day (`YYYY-MM-DD`), or pane id;
    /// `none` when the entry names none.
    pub key: String,
    pub entries: u64,
    pub cost_usd: Usd,
    /// Tokens over every entry that reported any, so a group of entries without
    /// token counts reads 0 rather than a misleading sum.
    pub tokens_in: u64,
    pub tokens_out: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LedgerSummary {
    pub by: LedgerGroupBy,
    pub groups: Vec<LedgerGroup>,
    pub total: LedgerGroup,
    /// The `since` boundary as RFC 3339, when one was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// Groups `entries` by `by`, newest key last; entries before `since_ms` are left out.
pub(crate) fn summarize(
    entries: &[crate::ledger::Entry],
    by: LedgerGroupBy,
    since_ms: Option<u64>,
) -> LedgerSummary {
    let mut groups: std::collections::BTreeMap<String, LedgerGroup> = Default::default();
    let mut total = LedgerGroup {
        key: String::new(),
        entries: 0,
        cost_usd: Usd::ZERO,
        tokens_in: 0,
        tokens_out: 0,
    };
    let count = |group: &mut LedgerGroup, entry: &crate::ledger::Entry| {
        group.entries += 1;
        group.cost_usd = group.cost_usd.saturating_add(entry.body.cost_usd);
        group.tokens_in += entry.body.tokens_in.unwrap_or_default();
        group.tokens_out += entry.body.tokens_out.unwrap_or_default();
    };
    for entry in entries
        .iter()
        .filter(|entry| since_ms.is_none_or(|since| entry.body.ts >= since))
    {
        let body = &entry.body;
        let key = match by {
            LedgerGroupBy::Task => body.task.clone(),
            LedgerGroupBy::Kind => body.kind.clone(),
            LedgerGroupBy::Model => body.model.clone(),
            LedgerGroupBy::Pane => body.pane_id.clone(),
            LedgerGroupBy::Day => Some(local_date(body.ts)),
        };
        let key = key.unwrap_or_else(|| "none".to_owned());
        count(
            groups.entry(key.clone()).or_insert_with(|| LedgerGroup {
                key,
                entries: 0,
                cost_usd: Usd::ZERO,
                tokens_in: 0,
                tokens_out: 0,
            }),
            entry,
        );
        count(&mut total, entry);
    }
    LedgerSummary {
        by,
        groups: groups.into_values().collect(),
        total,
        since: since_ms.and_then(rfc3339),
    }
}

/// The local day (`YYYY-MM-DD`) of a Unix millisecond timestamp.
pub(crate) fn local_date(unix_ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(unix_ms) * 1_000_000)
        .map(|at| {
            at.to_offset(crate::night::clock::local_offset())
                .date()
                .to_string()
        })
        .unwrap_or_default()
}

/// `YYYY-MM-DD` (local midnight) or an RFC 3339 timestamp as Unix milliseconds.
pub(crate) fn parse_since(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if !text.contains(['T', ' ']) {
        return time::Date::parse(
            text,
            &time::format_description::well_known::Iso8601::DEFAULT,
        )
        .map(|date| {
            date.midnight()
                .assume_offset(crate::night::clock::local_offset())
                .unix_timestamp_nanos()
                .div_euclid(1_000_000)
        })
        .ok()
        .and_then(|ms| u64::try_from(ms).ok())
        .ok_or_else(|| format!("since must be YYYY-MM-DD or RFC 3339, not {text:?}"));
    }
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        .map(|at| at.unix_timestamp_nanos().div_euclid(1_000_000))
        .map_err(|err| format!("since must be YYYY-MM-DD or RFC 3339, not {text:?}: {err}"))?
        .try_into()
        .map_err(|_| format!("since {text:?} is out of range"))
}

pub(crate) fn rfc3339(unix_ms: u64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(unix_ms) * 1_000_000)
        .ok()
        .and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{EntryBody, Source};

    fn entry(
        ts: u64,
        task: Option<&str>,
        cost: &str,
        tokens_in: Option<u64>,
    ) -> crate::ledger::Entry {
        let body = EntryBody {
            id: "c1".into(),
            seq: 1,
            ts,
            source: Source::Manual,
            pane_id: Some("w1:p1".into()),
            agent: None,
            kind: Some("codex".into()),
            model: Some("gpt".into()),
            task: task.map(str::to_owned),
            cost_usd: Usd::parse(cost).unwrap(),
            tokens_in,
            tokens_out: None,
            session: None,
            session_cost_usd: None,
            note: None,
            prev_hash: crate::security::audit::GENESIS_HASH.into(),
        };
        crate::ledger::Entry {
            body,
            hash: String::new(),
        }
    }

    #[test]
    fn summary_groups_by_each_key_and_sums_exactly() {
        let entries = [
            entry(1_000, Some("r1"), "0.10", Some(10)),
            entry(2_000, Some("r1"), "0.20", None),
            entry(3_000, None, "0.70", Some(5)),
        ];
        let by_task = summarize(&entries, LedgerGroupBy::Task, None);
        assert_eq!(by_task.groups.len(), 2);
        assert_eq!(by_task.groups[0].key, "none");
        assert_eq!(by_task.groups[1].key, "r1");
        assert_eq!(by_task.groups[1].cost_usd.to_decimal(), "0.3");
        assert_eq!(
            (by_task.groups[1].entries, by_task.groups[1].tokens_in),
            (2, 10)
        );
        assert_eq!(by_task.total.cost_usd.to_decimal(), "1");
        assert_eq!(by_task.total.entries, 3);
        assert_eq!(
            summarize(&entries, LedgerGroupBy::Kind, None).groups[0].key,
            "codex"
        );
        assert_eq!(
            summarize(&entries, LedgerGroupBy::Pane, None).groups[0].key,
            "w1:p1"
        );
        assert_eq!(
            summarize(&entries, LedgerGroupBy::Model, None).groups[0].key,
            "gpt"
        );
        assert_eq!(
            summarize(&entries, LedgerGroupBy::Day, None).groups.len(),
            1
        );
        let since = summarize(&entries, LedgerGroupBy::Task, Some(2_000));
        assert_eq!(since.total.entries, 2);
        assert_eq!(
            since.since.as_deref(),
            Some(rfc3339(2_000).unwrap().as_str())
        );
    }

    #[test]
    fn since_accepts_a_local_date_or_rfc3339() {
        let date = parse_since("2026-12-28").unwrap();
        let midnight = time::Date::parse(
            "2026-12-28",
            &time::format_description::well_known::Iso8601::DEFAULT,
        )
        .unwrap()
        .midnight()
        .assume_offset(crate::night::clock::local_offset());
        assert_eq!(
            date,
            u64::try_from(midnight.unix_timestamp() * 1_000).unwrap()
        );
        let stamp = parse_since("2026-12-28T01:02:03.004Z").unwrap();
        assert_eq!(stamp % 1_000, 4, "milliseconds are kept");
        assert_eq!(stamp / 1_000 % 60, 3, "so are seconds");
        assert!(parse_since("yesterday").is_err());
        assert!(rfc3339(0).unwrap().starts_with("1970-01-01T00:00:00"));
    }

    #[test]
    fn add_flags_parse_into_the_request() {
        let args: Vec<String> = [
            "--cost",
            "0.42",
            "--tokens-in",
            "10",
            "--tokens-out",
            "5",
            "--kind",
            "codex",
            "--task",
            "r1",
            "--note",
            "x",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let params = projection::parse(
            projection::command("add", LedgerAddProjection::arguments()),
            &args,
            LedgerAddProjection::from_matches,
        )
        .unwrap();
        assert_eq!(params.cost.to_decimal(), "0.42");
        assert_eq!((params.tokens_in, params.tokens_out), (Some(10), Some(5)));
        assert_eq!(params.kind.as_deref(), Some("codex"));
        assert!(params.pane_id.is_none());
        let bad: Vec<String> = ["--cost", "abc"].iter().map(|s| (*s).to_owned()).collect();
        assert!(matches!(
            projection::parse(
                projection::command("add", LedgerAddProjection::arguments()),
                &bad,
                LedgerAddProjection::from_matches,
            ),
            Err(projection::ParseError::Usage(_))
        ));
        projection::assert_choices_cover_api_enum::<LedgerGroupBy>(BY);
    }
}
