//! Render only controlled messages. Backend bodies can include private ticket data.
use super::contracts::ToolError;
use crate::personal_api::ApiRejection;

pub(super) fn classify(error: anyhow::Error) -> ToolError {
    if let Some(rejection) = error.downcast_ref::<ApiRejection>() {
        return ToolError::Http(rejection.0.as_u16(), rejection.2);
    }
    if let Some(err) = error.downcast_ref::<reqwest::Error>() {
        return if err.is_timeout() {
            ToolError::Timeout
        } else {
            ToolError::Transport
        };
    }
    if error.is::<serde_json::Error>() {
        return ToolError::InvalidResponse;
    }
    ToolError::Unavailable
}

pub(super) fn describe(error: ToolError) -> Option<String> {
    let text = match error {
        ToolError::InvalidArguments => return None,
        ToolError::Unavailable => "Tool unavailable",
        ToolError::Timeout => "RustGrid request timed out. Check state before retrying.",
        ToolError::Transport => "RustGrid transport failure. Check connectivity and current state.",
        ToolError::InvalidResponse => {
            "Invalid RustGrid response. Check current state before retrying."
        }
        ToolError::WorkerMissing => {
            "Worker absent from the returned worker list. No dispatch sent."
        }
        ToolError::WorkerOffline => "Worker is not online or busy. No dispatch sent.",
        ToolError::WorkerFull => "Worker has no available slots. No dispatch sent.",
        ToolError::Http(status, code) => {
            let hint = match status {
                400 | 422 => "Request rejected. Check inputs and run limits.",
                401 => "Authentication failed. Check the configured credential.",
                403 => "Forbidden. Check permissions, worker ownership and model access.",
                404 => "Resource unavailable. Check the identifier and access.",
                409 => "Conflict (409). Review the current state before requesting fresh approval.",
                412 => {
                    "Stale version (412). Read the ticket again and review the new ETag before requesting fresh approval."
                }
                429 => "Rate limited. Wait and check current state before retrying.",
                500..=599 => "RustGrid service failure. Check current state before retrying.",
                _ => "RustGrid rejected the request.",
            };
            let mut message = format!("{hint} HTTP {status}");
            if let Some(code) = code {
                message.push_str(&format!(" ({code})"));
            }
            return Some(message);
        }
    };
    Some(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_typed_failures_and_known_codes_reach_clients() {
        for status in [400, 401, 403, 404, 409, 412, 422, 429, 500, 503] {
            let error = ApiRejection(
                reqwest::StatusCode::from_u16(status).unwrap(),
                "private".into(),
                None,
            );
            let text = describe(classify(error.into())).unwrap();
            assert!(text.contains(&format!("HTTP {status}")));
            assert!(!text.contains("private"));
        }
        assert_eq!(
            describe(classify(anyhow::anyhow!("private 412"))).unwrap(),
            "Tool unavailable"
        );
        assert!(describe(ToolError::InvalidArguments).is_none());
    }
}
