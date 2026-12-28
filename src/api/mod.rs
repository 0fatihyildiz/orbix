mod agent_spawn;
pub mod client;
pub(crate) mod describe;
mod event_hub;
mod ledger;
mod messaging;
pub(crate) mod orchestrate;
mod pr;
pub mod schema;
mod server;
mod status;
mod subscriptions;
mod wait;

pub use crate::security::Security;
pub use event_hub::EventHub;
pub use server::ServerHandle;
pub(crate) use server::{api_method_name, api_response_result, start_server_with_stop_control};
pub use status::{read_runtime_status_at, RuntimeStatus};
pub(crate) use wait::rate_limited_now;

use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::api::schema::Request;

pub const SOCKET_PATH_ENV_VAR: &str = "ORBIX_SOCKET_PATH";

/// The published API schema document, embedded so `orbix api schema` and
/// `orbix api describe` work offline from the binary alone.
pub(crate) fn schema_document_json() -> &'static str {
    include_str!("../../docs/next/api/orbix-api.schema.json")
}

pub(crate) fn request_changes_ui(request: &Request) -> bool {
    request.method.operation().changes_ui
}

pub struct ApiRequestMessage {
    pub request: Request,
    pub respond_to: std::sync::mpsc::Sender<String>,
    pub response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
}

pub type ApiRequestSender = mpsc::UnboundedSender<ApiRequestMessage>;

pub fn socket_path() -> PathBuf {
    crate::session::active_api_socket_path()
}
