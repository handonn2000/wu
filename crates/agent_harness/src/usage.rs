//! Never refresh or write credentials: the running CLI owns its single-use refresh token.

use std::{path::PathBuf, sync::Arc};

use chrono::{DateTime, Utc};
use futures::AsyncReadExt as _;
use i18n::t;
use serde_json::Value;

pub use crate::{PlanUsage, UsageWindow};

pub struct UsageRequest {
    pub url: &'static str,
    pub headers: Vec<(&'static str, String)>,
    plan_label: Option<String>,
    parse_body: fn(&Value) -> Option<PlanUsage>,
}

impl UsageRequest {
    pub fn new(
        url: &'static str,
        headers: Vec<(&'static str, String)>,
        plan_label: Option<String>,
        parse_body: fn(&Value) -> Option<PlanUsage>,
    ) -> Self {
        Self {
            url,
            headers,
            plan_label,
            parse_body,
        }
    }

    pub fn parse(&self, body: &Value) -> Option<PlanUsage> {
        let mut usage = (self.parse_body)(body)?;
        if usage.plan_label.is_none() {
            usage.plan_label = self.plan_label.clone();
        }
        Some(usage)
    }
}

pub async fn execute_usage_request(
    request: UsageRequest,
    http: Arc<dyn http_client::HttpClient>,
) -> Result<PlanUsage, String> {
    let mut builder = http_client::Request::builder()
        .method(http_client::Method::GET)
        .uri(request.url);
    for (name, value) in &request.headers {
        builder = builder.header(*name, value);
    }
    let unavailable =
        |error: anyhow::Error| t!("Usage unavailable: {error}", error = error).to_string();
    let http_request = builder
        .body(http_client::AsyncBody::empty())
        .map_err(|error| unavailable(error.into()))?;
    let mut response = http.send(http_request).await.map_err(unavailable)?;
    if !response.status().is_success() {
        return Err(status_message(response.status().as_u16()));
    }
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .map_err(|error| unavailable(error.into()))?;
    let json: Value = serde_json::from_slice(&body).map_err(|error| unavailable(error.into()))?;
    request
        .parse(&json)
        .ok_or_else(|| t!("Usage unavailable: unexpected response").to_string())
}

pub fn status_message(status: u16) -> String {
    match status {
        401 | 403 => t!("Sign in again to see usage").to_string(),
        429 => t!("Usage is rate limited, try again soon").to_string(),
        _ => t!("Usage unavailable (HTTP {status})", status = status).to_string(),
    }
}

pub fn env_dir(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn parse_when(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::Number(n) => DateTime::<Utc>::from_timestamp(n.as_i64()?, 0),
        Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc)),
        _ => None,
    }
}
