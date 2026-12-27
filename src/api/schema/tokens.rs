use serde::{Deserialize, Serialize};

use crate::cli::projection::{cli_params, optional_text, Field, Input};
use crate::security::grants::Grants;
use crate::security::tokens::parse_ttl;
pub use crate::security::tokens::TokenInfo;

fn required_grants() -> Input<Grants> {
    Input::value("grants", "GRANTS", |slot: &mut Grants, value| {
        *slot = Grants::parse_list(value)?;
        Ok(())
    })
    .configure(|argument| {
        argument.required(true).help(
            "Grants the token carries, comma-separated: read, write, spawn, orchestrate, manage",
        )
    })
}

fn ttl() -> Input<Option<u64>> {
    Input::value("ttl", "DURATION", |slot, value| {
        *slot = Some(parse_ttl(value)?);
        Ok(())
    })
    .configure(|argument| {
        argument.help(
            "Lifetime, for example 30s, 10m, 24h, or 7d; the token never expires when omitted",
        )
    })
}

cli_params! {
    /// `token.create`: a token is returned once and stored as a digest.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TokenCreateParams => TokenCreateProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String> => Field::new(None).input(optional_text("name", "LABEL").order(0)),
        /// Grants the token carries; every request it signs must need one of them.
        pub grants: Grants => Field::new(Grants::default()).input(required_grants().order(1)),
        /// Only requests about this workspace are allowed; creation of
        /// workspaces, tabs, and worktrees is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None).input(optional_text("workspace", "WORKSPACE_ID").order(2)),
        /// Only requests about this team are allowed; requests that name no team
        /// are narrowed to it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None).input(optional_text("team", "TEAM").order(3)),
        /// Lifetime in milliseconds; the token never expires when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ttl_ms: Option<u64> => Field::new(None).input(ttl().order(4)),
        /// CLI-only: print the whole response instead of the token alone.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(Input::flag("json", |slot, _| {
            *slot = true;
            Ok(())
        })),
    }
}

/// `token.revoke`: the token's public id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TokenTarget {
    pub id: String,
}
