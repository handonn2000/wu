use anyhow::Result;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::Value;

use crate::{CancellationToken, Model, TurnSettings};

#[async_trait]
pub trait ModelProvider: Send + Sync + 'static {
    fn provider_id(&self) -> &str;

    async fn list_models(&self, force_refresh: bool) -> Result<Vec<Model>>;

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>>;
}

pub struct ModelCompletionRequest {
    pub settings: TurnSettings,
    pub messages: Vec<ModelMessage>,
    pub tools: Vec<ModelToolDefinition>,
}

#[derive(Clone, Debug)]
pub enum ModelMessage {
    System(String),
    User(String),
    Assistant {
        text: String,
        tool_calls: Vec<ModelToolCall>,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Clone, Debug)]
pub struct ModelToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug)]
pub struct ModelToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

pub enum ModelStreamChunk {
    TextDelta(String),
    ReasoningDelta(String),
    /// Providers assemble and decode argument deltas before emitting a call.
    ToolCall(ModelToolCall),
    /// A successful turn needs an explicit terminator. EOF can also mean a dropped connection.
    Finished(ModelFinishReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
}
