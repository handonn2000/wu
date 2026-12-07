use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use agent_spi::{
    CancellationToken, Model, ModelCompletionRequest, ModelFinishReason, ModelMessage,
    ModelProvider, ModelStreamChunk, ModelToolCall,
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use futures::{
    FutureExt as _, StreamExt as _,
    io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader},
    stream::{self, BoxStream},
};
use http_client::{AsyncBody, HttpClient, HttpRequestExt as _, Method, RedirectPolicy, Request};
use serde::Deserialize;
use serde_json::{Value, json};

const BASE_URL: &str = "https://api.deepseek.com";
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOOL_CALLS: usize = 32;

pub struct DeepSeekProvider {
    client: Arc<dyn HttpClient>,
    api_key: String,
    default_model: String,
}

impl DeepSeekProvider {
    pub fn new(
        client: Arc<dyn HttpClient>,
        api_key: String,
        default_model: String,
    ) -> Result<Self> {
        ensure!(!api_key.trim().is_empty(), "DeepSeek API key is empty");
        ensure!(!default_model.trim().is_empty(), "DeepSeek model is empty");
        Ok(Self {
            client,
            api_key,
            default_model,
        })
    }

    async fn request(&self, method: Method, path: &str, body: AsyncBody) -> Result<AsyncBody> {
        let mut authorization =
            http_client::http::HeaderValue::from_str(&format!("Bearer {}", self.api_key))
                .context("invalid DeepSeek API key")?;
        authorization.set_sensitive(true);
        let request = Request::builder()
            .method(method)
            .uri(format!("{BASE_URL}{path}"))
            .follow_redirects(RedirectPolicy::NoFollow)
            .timeout(Duration::from_secs(180))
            .header("Authorization", authorization)
            .header("Content-Type", "application/json")
            .body(body)?;
        let response = self.client.send(request).await?;
        ensure!(
            response.status().is_success(),
            "DeepSeek request failed (HTTP {})",
            response.status().as_u16()
        );
        Ok(response.into_body())
    }
}

#[async_trait]
impl ModelProvider for DeepSeekProvider {
    fn provider_id(&self) -> &str {
        "deepseek"
    }

    async fn list_models(&self, _: bool) -> Result<Vec<Model>> {
        #[derive(Deserialize)]
        struct Catalog {
            data: Vec<CatalogEntry>,
        }
        #[derive(Deserialize)]
        struct CatalogEntry {
            id: String,
        }
        let body = self
            .request(Method::GET, "/models", AsyncBody::default())
            .await?;
        let mut json = Vec::new();
        body.take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut json)
            .await?;
        ensure!(
            json.len() as u64 <= MAX_RESPONSE_BYTES,
            "DeepSeek model catalog is too large"
        );
        Ok(serde_json::from_slice::<Catalog>(&json)?
            .data
            .into_iter()
            .map(|entry| Model {
                label: entry.id.clone(),
                id: entry.id,
                description: None,
                reasoning_levels: Vec::new(),
                options: Vec::new(),
            })
            .collect())
    }

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>> {
        let messages = request
            .messages
            .into_iter()
            .map(encode_message)
            .collect::<Vec<_>>();
        let tools = request.tools.into_iter().map(|tool| json!({
            "type":"function","function":{"name":tool.name,"description":tool.description,"parameters":tool.input_schema}
        })).collect::<Vec<_>>();
        let mut request_body = json!({
            "model":request.settings.model.as_deref().unwrap_or(&self.default_model),
            "messages":messages,
            "thinking":{"type":"disabled"},
            "stream":true,
        });
        if !tools.is_empty() {
            request_body["tools"] = json!(tools);
        }
        let response = self
            .request(
                Method::POST,
                "/chat/completions",
                serde_json::to_vec(&request_body)?.into(),
            )
            .fuse();
        let cancelled = cancellation.cancelled().fuse();
        futures::pin_mut!(response, cancelled);
        let body = futures::select_biased! {
            () = cancelled => bail!("DeepSeek request interrupted"),
            body = response => body?,
        };
        Ok(decode_stream(body))
    }
}

fn encode_message(message: ModelMessage) -> Value {
    match message {
        ModelMessage::System(content) => json!({"role":"system","content":content}),
        ModelMessage::User(content) => json!({"role":"user","content":content}),
        ModelMessage::ToolResult {
            call_id, content, ..
        } => json!({"role":"tool","tool_call_id":call_id,"content":content}),
        ModelMessage::Assistant { text, tool_calls } if tool_calls.is_empty() => {
            json!({"role":"assistant","content":text})
        }
        ModelMessage::Assistant { text, tool_calls } => json!({
            "role":"assistant","content":text,"tool_calls":tool_calls.into_iter().map(|call| json!({
                "id":call.id,"type":"function","function":{"name":call.name,"arguments":call.input.to_string()},
            })).collect::<Vec<_>>()
        }),
    }
}

#[derive(Deserialize)]
struct DataFrame {
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolDelta>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: usize,
    id: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct PartialCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

fn decode_stream(body: AsyncBody) -> BoxStream<'static, Result<ModelStreamChunk>> {
    let state = (
        BufReader::new(body.take(MAX_RESPONSE_BYTES)).lines(),
        BTreeMap::<usize, PartialCall>::new(),
        VecDeque::new(),
        false,
    );
    stream::try_unfold(
        state,
        |(mut lines, mut calls, mut events, mut finished)| async move {
            loop {
                if let Some(event) = events.pop_front() {
                    return Ok(Some((event, (lines, calls, events, finished))));
                }
                if finished {
                    return Ok(None);
                }
                let line = lines
                    .next()
                    .await
                    .transpose()?
                    .context("DeepSeek stream ended before its finish reason")?;
                let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                    continue;
                };
                ensure!(
                    data != "[DONE]",
                    "DeepSeek stream did not provide a finish reason"
                );
                let Some(choice) = serde_json::from_str::<DataFrame>(data)?
                    .choices
                    .into_iter()
                    .next()
                else {
                    continue;
                };
                if let Some(text) = choice.delta.content.filter(|text| !text.is_empty()) {
                    events.push_back(ModelStreamChunk::TextDelta(text));
                }
                if let Some(text) = choice
                    .delta
                    .reasoning_content
                    .filter(|text| !text.is_empty())
                {
                    events.push_back(ModelStreamChunk::ReasoningDelta(text));
                }
                for delta in choice.delta.tool_calls {
                    ensure!(
                        delta.index < MAX_TOOL_CALLS,
                        "DeepSeek exceeded the tool call limit"
                    );
                    let call = calls.entry(delta.index).or_default();
                    if let Some(id) = delta.id {
                        call.id = Some(id);
                    }
                    if let Some(function) = delta.function {
                        if let Some(name) = function.name {
                            call.name = Some(name);
                        }
                        if let Some(arguments) = function.arguments {
                            call.arguments.push_str(&arguments);
                        }
                    }
                }
                if let Some(reason) = choice.finish_reason {
                    let reason = match reason.as_str() {
                        "stop" => ModelFinishReason::Stop,
                        "tool_calls" => ModelFinishReason::ToolCalls,
                        "length" => ModelFinishReason::Length,
                        "content_filter" => ModelFinishReason::ContentFilter,
                        _ => return Err(anyhow!("DeepSeek reported an unsupported finish reason")),
                    };
                    if reason == ModelFinishReason::ToolCalls {
                        for (_, call) in std::mem::take(&mut calls) {
                            events.push_back(ModelStreamChunk::ToolCall(ModelToolCall {
                                id: call.id.context("DeepSeek tool call omitted its ID")?,
                                name: call.name.context("DeepSeek tool call omitted its name")?,
                                input: serde_json::from_str(&call.arguments)
                                    .context("DeepSeek returned invalid tool arguments")?,
                            }));
                        }
                    } else {
                        ensure!(
                            calls.is_empty(),
                            "DeepSeek finished with incomplete tool calls"
                        );
                    }
                    finished = true;
                    events.push_back(ModelStreamChunk::Finished(reason));
                }
            }
        },
    )
    .boxed()
}

#[cfg(test)]
mod tests {
    use futures::TryStreamExt as _;

    use super::*;

    #[test]
    fn streams_a_tool_only_after_its_argument_fragments_are_complete() {
        let events = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"main.rs\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = futures::executor::block_on(
            decode_stream(events.to_owned().into()).try_collect::<Vec<_>>(),
        )
        .expect("tool stream");
        assert!(matches!(chunks.as_slice(), [
            ModelStreamChunk::ToolCall(call), ModelStreamChunk::Finished(ModelFinishReason::ToolCalls)
        ] if call.id == "call-1" && call.input == json!({"path":"main.rs"})));
    }
}
