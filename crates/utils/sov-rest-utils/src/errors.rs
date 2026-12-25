//! Common error types.

use axum::extract::OriginalUri;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tracing::error;

use crate::{json_obj, ErrorObject};

/// Errors that can be reported to clients over HTTP or WebSocket.
pub trait ReportableWsError: std::fmt::Debug + Sized + Send + Sync + 'static {
    /// Convert the error into a JSON string that can be sent over a WebSocket.
    fn to_json(&self) -> String;

    /// Whether the error is recoverable without closing the channel.
    /// Defaults to false.
    fn is_recoverable(&self) -> bool {
        false
    }
}

/// Lets infallible subscription streams (`Result<T, Infallible>`) be served without
/// each caller defining its own uninhabited error type.
impl ReportableWsError for std::convert::Infallible {
    fn to_json(&self) -> String {
        match *self {}
    }
}

/// A 404 response useful as a [`axum::Router::fallback`].
pub async fn global_404(OriginalUri(uri): OriginalUri) -> Response {
    ErrorObject {
        status: StatusCode::NOT_FOUND,
        message: "Not Found".to_string(),
        details: json_obj!({
            "url": uri.to_string(),
        }),
    }
    .into_response()
}

/// Returns a 501 error.
pub fn not_implemented_501() -> Response {
    ErrorObject {
        status: StatusCode::NOT_IMPLEMENTED,
        message: "Not implemented yet".to_string(),
        details: Default::default(),
    }
    .into_response()
}

/// For a resource that existed and has since been pruned, which is not the same answer as
/// one that was never assigned.
pub fn gone_410(
    resource_name_capitalized: &str,
    resource_id: impl ToString,
    oldest: u64,
) -> Response {
    ErrorObject {
        status: StatusCode::GONE,
        message: format!(
            "{} '{}' has been pruned; the oldest available is '{}'",
            resource_name_capitalized,
            resource_id.to_string(),
            oldest
        ),
        details: json_obj!({
            "id": resource_id.to_string(),
            "oldest_available": oldest,
        }),
    }
    .into_response()
}

/// Returns a 404 error when the given resource was not found.
pub fn not_found_404(resource_name_capitalized: &str, resource_id: impl ToString) -> Response {
    ErrorObject {
        status: StatusCode::NOT_FOUND,
        message: format!(
            "{} '{}' not found",
            resource_name_capitalized,
            resource_id.to_string()
        ),
        details: json_obj!({
            "id": resource_id.to_string(),
        }),
    }
    .into_response()
}

/// Returns a custom 400 error.
pub fn bad_request_400(message: &str, err: impl ToString) -> Response {
    ErrorObject {
        status: StatusCode::BAD_REQUEST,
        message: message.to_string(),
        details: json_obj!({
            "error": err.to_string(),
        }),
    }
    .into_response()
}

/// Returns a 503 error to be used when the sequencer is overloaded.
pub fn sequencer_overloaded_503(reason: &str) -> ErrorObject {
    ErrorObject {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "The sequencer is temporarily overloaded. Try again in a few seconds".to_string(),
        details: json_obj!({"reason":  reason}),
    }
}

/// Returns a 500 error to be used when a database error occurred.
pub fn database_error_500(err: impl ToString) -> ErrorObject {
    // We don't include the database error in the response, because it may
    // contain sensitive information.
    //
    // FIXME(security): logging it is useful, but we should not even be doing that.
    error!(
        error = err.to_string(),
        "Database error while serving request."
    );

    ErrorObject {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Internal server error".to_string(),
        details: json_obj!({}),
    }
}

/// Converts [`database_error_500`] into a [`Response`].
pub fn database_error_response_500(err: impl ToString) -> Response {
    database_error_500(err).into_response()
}

/// Returns a 500 internal server error.
pub fn internal_server_error_response_500(err: impl ToString) -> Response {
    internal_server_error_500(err).into_response()
}

/// Returns a 500 internal server error.
pub fn internal_server_error_500(err: impl ToString) -> ErrorObject {
    tracing::error!(error = err.to_string(), "500 error while serving request");

    ErrorObject {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Internal server error".to_string(),
        details: json_obj!({
            "error": err.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {

    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn check_404() {
        let r404 = not_found_404("MY RESOURCE", "id-101");
        assert_eq!(StatusCode::from_u16(404).unwrap(), r404.status());
    }

    #[test]
    fn check_500() {
        let r500 = internal_server_error_response_500("check check");
        assert_eq!(StatusCode::from_u16(500).unwrap(), r500.status());
    }

    #[tokio::test]
    async fn test_global_404_fallback() {
        let router = axum::Router::new().fallback(global_404);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/doesnt-exist-foorbar")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: ErrorObject = serde_json::from_slice(&body).unwrap();

        assert_eq!("Not Found", error.message);
        assert_eq!(
            error.details.get("url").unwrap().to_string(),
            "\"/doesnt-exist-foorbar\"".to_string()
        );
    }
}
