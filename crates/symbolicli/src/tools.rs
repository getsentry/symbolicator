//! Invocation of Symbolicator tools through Sentry's native-tools endpoints.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::Deserialize;

use crate::settings::Tool;

/// The error body Sentry returns for failed requests.
#[derive(Debug, Deserialize)]
struct ErrorResponse {
    detail: String,
}

impl Tool {
    fn endpoint(self) -> String {
        match self {
            Tool::GetMetadata => "metadata/".to_owned(),
        }
    }
}

/// Invokes `tool` on the given event and returns the tool's JSON response.
pub async fn invoke(
    client: &reqwest::Client,
    tool: Tool,
    base_invocation_url: Url,
) -> Result<serde_json::Value> {
    let url = base_invocation_url
        .join(&tool.endpoint())
        .context("Invalid tool URL")?;

    tracing::info!(%url, ?tool, "invoking tool");

    let response = client
        .get(url)
        .send()
        .await
        .context("Failed to send request")?;

    let status = response.status();
    if status.is_success() {
        return response
            .json()
            .await
            .context("Failed to decode tool response");
    }

    // Sentry reports errors as `{"detail": "..."}`; fall back to the status
    // text if the body is missing or has a different shape.
    let reason = match response.json::<ErrorResponse>().await {
        Ok(ErrorResponse { detail }) => detail,
        Err(_) => status
            .canonical_reason()
            .unwrap_or("unknown error")
            .to_owned(),
    };
    bail!("Tool call failed ({status}): {reason}");
}
