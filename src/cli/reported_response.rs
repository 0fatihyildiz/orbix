use std::fmt;

use crate::api::schema::ErrorResponse;

/// Marker error for an error response the server already sent, carried so the
/// edge that surfaces it prints the response as JSON (exit 1) instead of a
/// transport error. Distinct from `server_not_running`, which some commands
/// recover from; an error response is final.
#[derive(Debug)]
pub(super) struct ErrorResponseReported {
    pub(super) response: ErrorResponse,
}

impl fmt::Display for ErrorResponseReported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.response.error.message)
    }
}

impl std::error::Error for ErrorResponseReported {}

pub(super) fn reported(response: ErrorResponse) -> std::io::Error {
    std::io::Error::other(ErrorResponseReported { response })
}

pub(crate) fn was_reported(err: &std::io::Error) -> bool {
    err.get_ref()
        .and_then(|source| source.downcast_ref::<ErrorResponseReported>())
        .is_some()
}

pub(crate) fn reported_response(err: &std::io::Error) -> Option<&ErrorResponse> {
    err.get_ref()
        .and_then(|source| source.downcast_ref::<ErrorResponseReported>())
        .map(|reported| &reported.response)
}
