use crate::api::schema::{ErrorBody, ErrorResponse, ResponseResult, SuccessResponse};

pub(crate) fn encode_success(id: String, result: ResponseResult) -> String {
    serde_json::to_string(&SuccessResponse { id, result }).unwrap()
}

pub(crate) fn encode_error(id: String, code: &str, message: impl Into<String>) -> String {
    encode_error_body(
        id,
        ErrorBody {
            code: code.into(),
            message: message.into(),
            candidates: Vec::new(),
            isolation: None,
        },
    )
}

pub(super) fn encode_error_body(id: String, error: ErrorBody) -> String {
    serde_json::to_string(&ErrorResponse { id, error }).unwrap()
}

/// An error envelope whose `error` carries structured fields beside `code` and
/// `message`, such as the `conflicts` of `reservation_conflict` or the
/// `claimed_by` of `task_already_claimed`.
pub(super) fn encode_error_details(
    id: String,
    code: &str,
    message: &str,
    details: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
) -> String {
    let mut error = serde_json::json!({ "code": code, "message": message });
    if let serde_json::Value::Object(body) = &mut error {
        body.extend(
            details
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value)),
        );
    }
    serde_json::to_string(&serde_json::json!({ "id": id, "error": error })).unwrap()
}
