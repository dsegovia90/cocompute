//! OpenAI-compatible backend.
//!
//! Lets the host serve models from any server that speaks the OpenAI HTTP API
//! (`/v1/models`, `/v1/chat/completions`, `/v1/embeddings`) instead of Ollama:
//! llama.cpp's server, vLLM, LM Studio, Radiance and others. An optional bearer
//! key is sent on every request for servers that require one.

use common::{
    helpers::write_frame,
    protocols::{
        ChatStreamFrame, Metering, Response,
        chat::{
            ChatMessage, ChatRequest, ChatResponse, ToolCall, ToolCallFunction, ToolDefinition,
        },
        embeddings::{EmbeddingsRequest, EmbeddingsResponse},
    },
};
use serde_json::{Value, json};
use std::time::Duration;

use crate::ollama::ollama_model_name;

/// How long to wait for the TCP/TLS connection to the backend.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the backend may stay silent mid-response. Generous on purpose: a long
/// prompt can take minutes to read before the first token arrives.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Total time allowed for listing models, so a stalled backend cannot hang
/// registration or the heartbeat.
const LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest non-streaming response body accepted (matches the wire frame limit).
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// How much of an error body is read for the log line.
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
/// Longest single server-sent event line accepted.
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
/// Most tool calls accepted in one streamed response.
const MAX_TOOL_CALLS: usize = 64;
/// Largest accumulated arguments string for one streamed tool call.
const MAX_TOOL_ARGUMENTS_BYTES: usize = 1024 * 1024;
/// Longest accumulated function name for one streamed tool call.
const MAX_TOOL_NAME_BYTES: usize = 256;

/// Client for an OpenAI-compatible server.
#[derive(Clone)]
pub(crate) struct OpenAiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
}

impl std::fmt::Debug for OpenAiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("OpenAiClient")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl OpenAiClient {
    /// `base_url` is the API root including the version segment,
    /// e.g. `http://localhost:8080/v1`.
    pub(crate) fn new(base_url: &str, api_key: Option<String>) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(IDLE_TIMEOUT)
            // The backend URL is fixed by the operator. Following redirects would let
            // the backend send prompts, and requests from this machine, somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build backend HTTP client: {e}"))?;
        Ok(Self {
            http,
            base_url: normalize_base_url(base_url),
            api_key: api_key.filter(|k| !k.trim().is_empty()),
        })
    }

    pub(crate) fn has_api_key(&self) -> bool {
        self.api_key.is_some()
    }

    /// True when a key would be sent in clear text to a machine other than this one.
    pub(crate) fn sends_key_over_plain_http(&self) -> bool {
        self.has_api_key() && is_plain_http_to_remote_host(&self.base_url)
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.http.get(format!("{}{path}", self.base_url)))
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.http.post(format!("{}{path}", self.base_url)))
    }

    fn authorize(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => req.bearer_auth(key),
            None => req,
        }
    }

    /// List the model ids the server offers (`GET /models`).
    pub(crate) async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        let resp = self
            .get("/models")
            .timeout(LIST_MODELS_TIMEOUT)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("failed to reach backend at {}: {e}", self.base_url))?;
        let body = read_json(resp, "list models").await?;
        Ok(parse_model_ids(&body))
    }

    pub(crate) async fn embeddings(&self, req: EmbeddingsRequest) -> anyhow::Result<Response> {
        let body = json!({ "model": ollama_model_name(&req.model), "input": req.text });

        let start = std::time::Instant::now();
        let resp = self
            .post("/embeddings")
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("backend embeddings error: {e}"))?;
        let body = read_json(resp, "embeddings").await?;
        let compute_ms = start.elapsed().as_millis() as u64;

        let embeddings: Vec<f32> = body["data"][0]["embedding"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("backend embeddings response has no data[0].embedding"))?
            .iter()
            .filter_map(|v| v.as_f64().map(|f| f as f32))
            .collect();

        let (prompt_tokens, _) = parse_usage(&body["usage"]);

        Ok(Response::Embeddings {
            result: EmbeddingsResponse::new(embeddings),
            metering: Metering {
                prompt_tokens,
                completion_tokens: 0,
                compute_ms,
            },
        })
    }

    pub(crate) async fn chat(&self, req: ChatRequest) -> anyhow::Result<Response> {
        let body = build_chat_body(&req, false)?;

        let start = std::time::Instant::now();
        let resp = self
            .post("/chat/completions")
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("backend chat error: {e}"))?;
        let body = read_json(resp, "chat").await?;
        let compute_ms = start.elapsed().as_millis() as u64;

        let message = &body["choices"][0]["message"];
        if message.is_null() {
            anyhow::bail!("backend chat response has no choices[0].message");
        }

        let tool_calls = message["tool_calls"]
            .as_array()
            .map(|calls| calls.iter().filter_map(parse_tool_call).collect())
            .unwrap_or_default();

        let (prompt_tokens, completion_tokens) = parse_usage(&body["usage"]);

        Ok(Response::Chat {
            result: ChatResponse {
                message: ChatMessage {
                    role: message["role"].as_str().unwrap_or("assistant").to_string(),
                    content: message["content"].as_str().unwrap_or_default().to_string(),
                    images: vec![],
                    tool_calls,
                    tool_call_id: None,
                },
            },
            metering: Metering {
                prompt_tokens,
                completion_tokens,
                compute_ms,
            },
        })
    }

    /// Stream a chat completion to the orchestrator as frames.
    /// Unlike Ollama, OpenAI-compatible servers stream tool calls, so requests
    /// with tools are streamed too.
    pub(crate) async fn chat_stream(
        &self,
        req: ChatRequest,
        send: &mut iroh::endpoint::SendStream,
    ) -> anyhow::Result<()> {
        // Validate the request before announcing a stream.
        let body = build_chat_body(&req, true)?;

        write_frame(send, Response::ChatStreamStart).await?;

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let produce = self.stream_chat(body, tx);
        // `move` so the receiver is dropped as soon as forwarding ends.
        let forward = async move {
            while let Some(frame) = rx.recv().await {
                write_frame(send, frame).await?;
            }
            anyhow::Ok(())
        };
        // If the orchestrator goes away, forwarding fails and the backend request is
        // dropped with it, so an abandoned stream stops generating.
        run_until_first_error(produce, forward).await
    }

    /// Run a streaming chat completion, sending each frame on `tx` in order:
    /// content and thinking deltas as they arrive, then any tool calls, then
    /// `Done` with the metering.
    pub(crate) async fn stream_chat(
        &self,
        body: Value,
        tx: tokio::sync::mpsc::Sender<ChatStreamFrame>,
    ) -> anyhow::Result<()> {
        let emit = async |frame: ChatStreamFrame| {
            tx.send(frame)
                .await
                .map_err(|_| anyhow::anyhow!("stream receiver closed"))
        };

        let start = std::time::Instant::now();
        let resp = self
            .post("/chat/completions")
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("backend stream error: {e}"))?;
        let mut resp = ensure_success(resp, "chat stream").await?;

        let mut sse = SseParser::default();
        let mut tools = ToolCallAccumulator::default();
        let mut prompt_tokens: u32 = 0;
        let mut completion_tokens: u32 = 0;
        let mut finished = false;

        'read: loop {
            let chunk = match resp.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("backend stream chunk error: {e}");
                    break;
                }
            };

            for data in sse.push(&chunk)? {
                if data == "[DONE]" {
                    finished = true;
                    break 'read;
                }
                let event: Value = match serde_json::from_str(&data) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("skipping unparseable stream event: {e}");
                        continue;
                    }
                };

                if !event["usage"].is_null() {
                    (prompt_tokens, completion_tokens) = parse_usage(&event["usage"]);
                }

                let delta = &event["choices"][0]["delta"];
                if let Some(content) = delta["content"].as_str()
                    && !content.is_empty()
                {
                    emit(ChatStreamFrame::Delta(content.to_string())).await?;
                }
                if let Some(thinking) = reasoning_text(delta)
                    && !thinking.is_empty()
                {
                    emit(ChatStreamFrame::Thinking(thinking.to_string())).await?;
                }
                if let Some(calls) = delta["tool_calls"].as_array() {
                    tools.push(calls)?;
                }
            }
        }
        if !finished {
            tracing::debug!("backend stream ended without a [DONE] marker");
        }

        let tool_calls = tools.finish();
        if !tool_calls.is_empty() {
            tracing::info!("response contains {} tool calls", tool_calls.len());
            emit(ChatStreamFrame::ToolCalls(tool_calls)).await?;
        }

        emit(ChatStreamFrame::Done(Metering {
            prompt_tokens,
            completion_tokens,
            compute_ms: start.elapsed().as_millis() as u64,
        }))
        .await
    }
}

/// Trim whitespace and trailing slashes so paths can be appended directly.
pub(crate) fn normalize_base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

/// Drive both halves of a stream. The first error returns immediately and drops
/// the other half, cancelling whatever it was doing.
async fn run_until_first_error(
    a: impl Future<Output = anyhow::Result<()>>,
    b: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    tokio::try_join!(a, b).map(|_| ())
}

/// True for an `http://` URL whose host is not this machine.
pub(crate) fn is_plain_http_to_remote_host(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    match url.host_str() {
        Some(host) => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            match host.parse::<std::net::IpAddr>() {
                Ok(ip) => !ip.is_loopback(),
                Err(_) => !host.eq_ignore_ascii_case("localhost"),
            }
        }
        None => false,
    }
}

/// Read a response body, refusing to buffer more than `limit` bytes.
async fn read_capped(mut resp: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > limit {
            anyhow::bail!("backend response is larger than {limit} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Return the response if it succeeded, or an error carrying the status and
/// the start of the body.
async fn ensure_success(resp: reqwest::Response, what: &str) -> anyhow::Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    // Read only the start of the body: enough for a log line, never unbounded.
    let mut resp = resp;
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    let snippet: String = String::from_utf8_lossy(&body).chars().take(300).collect();
    anyhow::bail!("backend {what} failed with HTTP {status}: {snippet}")
}

async fn read_json(resp: reqwest::Response, what: &str) -> anyhow::Result<Value> {
    let resp = ensure_success(resp, what).await?;
    let body = read_capped(resp, MAX_BODY_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!("backend {what} response could not be read: {e}"))?;
    serde_json::from_slice(&body)
        .map_err(|e| anyhow::anyhow!("backend {what} returned invalid JSON: {e}"))
}

/// Extract model ids from a `GET /models` response.
pub(crate) fn parse_model_ids(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| m["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Read `(prompt_tokens, completion_tokens)` from a `usage` object.
pub(crate) fn parse_usage(usage: &Value) -> (u32, u32) {
    let read = |key: &str| usage[key].as_u64().unwrap_or(0) as u32;
    (read("prompt_tokens"), read("completion_tokens"))
}

/// Servers disagree on the name of the reasoning delta field.
fn reasoning_text(delta: &Value) -> Option<&str> {
    delta["reasoning_content"]
        .as_str()
        .or_else(|| delta["reasoning"].as_str())
}

/// Build the JSON body for `POST /chat/completions`.
///
/// Fails if a message carries an image that is not embedded base64 data.
pub(crate) fn build_chat_body(req: &ChatRequest, stream: bool) -> anyhow::Result<Value> {
    let messages = req
        .messages
        .iter()
        .map(convert_message)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut body = json!({
        "model": ollama_model_name(&req.model),
        "messages": messages,
        "stream": stream,
    });

    if let Some(temperature) = req.temperature {
        body["temperature"] = json!(temperature);
    }

    // Match the Ollama backend: thinking is off unless the client asks for it.
    // When it is requested the server's own default effort applies.
    if !req.think.unwrap_or(false) {
        body["reasoning_effort"] = json!("none");
    }

    if !req.tools.is_empty() {
        let tools = convert_tools(&req.tools);
        tracing::info!(
            "forwarding {} tool definitions to backend ({} given)",
            tools.len(),
            req.tools.len()
        );
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
    }

    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }

    Ok(body)
}

/// Convert a protocol message into an OpenAI chat message.
pub(crate) fn convert_message(m: &ChatMessage) -> anyhow::Result<Value> {
    let mut msg = json!({ "role": m.role });

    if m.images.is_empty() {
        // An assistant turn that only calls tools has no text.
        msg["content"] = if m.content.is_empty() && !m.tool_calls.is_empty() {
            Value::Null
        } else {
            json!(m.content)
        };
    } else {
        let mut parts = Vec::with_capacity(m.images.len() + 1);
        if !m.content.is_empty() {
            parts.push(json!({ "type": "text", "text": m.content }));
        }
        for image in &m.images {
            parts.push(
                json!({ "type": "image_url", "image_url": { "url": image_data_url(image)? } }),
            );
        }
        msg["content"] = Value::Array(parts);
    }

    if !m.tool_calls.is_empty() {
        msg["tool_calls"] = m
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": tc.call_type,
                    "function": { "name": tc.function.name, "arguments": tc.function.arguments },
                })
            })
            .collect();
    }

    if let Some(id) = &m.tool_call_id {
        msg["tool_call_id"] = json!(id);
    }

    Ok(msg)
}

/// Turn an image from a request into a data URL for the backend.
///
/// Only embedded image data is accepted: bare base64, or a `data:image/...;base64,`
/// URL. Anything else is refused, in particular `http(s)://` URLs. Requests come
/// from remote consumers, and a backend that fetches image URLs would make those
/// requests from inside this machine's network on their behalf.
pub(crate) fn image_data_url(image: &str) -> anyhow::Result<String> {
    if let Some(rest) = image.strip_prefix("data:") {
        let payload = rest
            .strip_prefix("image/")
            .and_then(|r| r.split_once(";base64,"))
            .map(|(_, payload)| payload);
        return match payload {
            Some(payload) if is_base64(payload) => Ok(image.to_string()),
            _ => Err(anyhow::anyhow!(
                "image data URL must be data:image/<type>;base64,<data>"
            )),
        };
    }
    if !is_base64(image) {
        anyhow::bail!("images must be embedded base64 data; remote URLs are not fetched");
    }
    let mime = if image.starts_with("iVBOR") {
        "image/png"
    } else if image.starts_with("R0lGOD") {
        "image/gif"
    } else if image.starts_with("UklGR") {
        "image/webp"
    } else {
        "image/jpeg"
    };
    Ok(format!("data:{mime};base64,{image}"))
}

/// True for a non-empty string made only of base64 characters (standard or
/// URL-safe alphabet, optional padding). This is what rules out URLs: `:` is
/// not a base64 character.
fn is_base64(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

/// Convert protocol tool definitions into OpenAI `tools` entries.
/// Tools whose `parameters` JSON is invalid are dropped (with a warning).
pub(crate) fn convert_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            let parameters: Value = match serde_json::from_str(&t.function.parameters) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        "tool '{}' has invalid parameters JSON: {e}",
                        t.function.name
                    );
                    return None;
                }
            };
            Some(json!({
                "type": "function",
                "function": {
                    "name": t.function.name,
                    "description": t.function.description,
                    "parameters": parameters,
                },
            }))
        })
        .collect()
}

/// Parse one complete tool call from a non-streaming response.
fn parse_tool_call(call: &Value) -> Option<ToolCall> {
    let name = call["function"]["name"].as_str()?;
    Some(ToolCall {
        id: tool_call_id(call["id"].as_str()),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: name.to_string(),
            arguments: arguments_string(&call["function"]["arguments"]),
        },
    })
}

/// Use the server's id, or mint one when it sends none.
fn tool_call_id(id: Option<&str>) -> String {
    match id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => format!("call_{}", uuid::Uuid::new_v4().simple()),
    }
}

/// Arguments are a JSON string per the spec, but some servers send an object.
fn arguments_string(arguments: &Value) -> String {
    match arguments {
        Value::String(s) => s.clone(),
        Value::Null => "{}".to_string(),
        other => other.to_string(),
    }
}

/// Splits a byte stream into server-sent event `data:` payloads.
/// Chunks can end mid-line, so partial lines are buffered until completed.
#[derive(Default)]
pub(crate) struct SseParser {
    buf: Vec<u8>,
    /// Bytes of `buf` already searched for a newline, so a long line is not rescanned.
    scanned: usize,
}

impl SseParser {
    /// Fails if a single line grows past `MAX_SSE_LINE_BYTES`.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<String>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(offset) = self.buf[self.scanned..].iter().position(|&b| b == b'\n') {
            let pos = self.scanned + offset;
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            self.scanned = 0;
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if !data.is_empty() {
                    out.push(data.to_string());
                }
            }
        }
        self.scanned = self.buf.len();
        if self.buf.len() > MAX_SSE_LINE_BYTES {
            anyhow::bail!("backend sent a stream line longer than {MAX_SSE_LINE_BYTES} bytes");
        }
        Ok(out)
    }
}

/// Assembles streamed tool calls, which arrive as fragments keyed by index:
/// the id and name once, the arguments string in pieces.
#[derive(Default)]
pub(crate) struct ToolCallAccumulator {
    calls: Vec<PartialToolCall>,
}

#[derive(Default)]
struct PartialToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl ToolCallAccumulator {
    /// Fails if the backend sends more tool calls, or larger ones, than the limits
    /// above. The index and sizes come from the backend and are not trusted.
    pub(crate) fn push(&mut self, deltas: &[Value]) -> anyhow::Result<()> {
        for delta in deltas {
            let index = delta["index"].as_u64().unwrap_or(0);
            if index >= MAX_TOOL_CALLS as u64 {
                anyhow::bail!("backend sent tool call index {index}, limit is {MAX_TOOL_CALLS}");
            }
            let index = index as usize;
            if self.calls.len() <= index {
                self.calls.resize_with(index + 1, PartialToolCall::default);
            }
            let call = &mut self.calls[index];
            if let Some(id) = delta["id"].as_str()
                && !id.is_empty()
            {
                call.id = Some(id.to_string());
            }
            if let Some(name) = delta["function"]["name"].as_str() {
                call.name.push_str(name);
            }
            match &delta["function"]["arguments"] {
                Value::String(s) => call.arguments.push_str(s),
                Value::Null => {}
                other => call.arguments.push_str(&other.to_string()),
            }
            if call.arguments.len() > MAX_TOOL_ARGUMENTS_BYTES
                || call.name.len() > MAX_TOOL_NAME_BYTES
            {
                anyhow::bail!("backend sent an oversized tool call");
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Vec<ToolCall> {
        self.calls
            .into_iter()
            .filter(|c| !c.name.is_empty())
            .map(|c| ToolCall {
                id: tool_call_id(c.id.as_deref()),
                call_type: "function".to_string(),
                function: ToolCallFunction {
                    name: c.name,
                    arguments: if c.arguments.is_empty() {
                        "{}".to_string()
                    } else {
                        c.arguments
                    },
                },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::protocols::chat::ToolFunctionDef;

    fn message(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: content.to_string(),
            images: vec![],
            tool_calls: vec![],
            tool_call_id: None,
        }
    }

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "some-model".to_string(),
            messages,
            temperature: None,
            stream: false,
            think: None,
            tools: vec![],
        }
    }

    #[test]
    fn base_url_is_trimmed() {
        assert_eq!(
            normalize_base_url(" http://localhost:8080/v1/ "),
            "http://localhost:8080/v1"
        );
        assert_eq!(
            normalize_base_url("http://localhost:8080/v1"),
            "http://localhost:8080/v1"
        );
    }

    #[test]
    fn empty_api_key_is_treated_as_unset() {
        let client = OpenAiClient::new("http://localhost:8080/v1", Some("  ".to_string())).unwrap();
        assert!(client.api_key.is_none());
    }

    #[test]
    fn debug_output_hides_the_api_key() {
        let client =
            OpenAiClient::new("http://localhost:8080/v1", Some("sk-secret".to_string())).unwrap();
        assert!(!format!("{client:?}").contains("sk-secret"));
    }

    #[test]
    fn model_ids_are_parsed() {
        let body =
            json!({ "object": "list", "data": [{ "id": "a" }, { "id": "b" }, { "nope": 1 }] });
        assert_eq!(parse_model_ids(&body), vec!["a", "b"]);
        assert!(parse_model_ids(&json!({})).is_empty());
    }

    #[test]
    fn usage_is_parsed_and_defaults_to_zero() {
        assert_eq!(
            parse_usage(&json!({ "prompt_tokens": 12, "completion_tokens": 34 })),
            (12, 34)
        );
        assert_eq!(parse_usage(&Value::Null), (0, 0));
    }

    #[test]
    fn plain_message_keeps_role_and_content() {
        let msg = convert_message(&message("system", "be brief")).unwrap();
        assert_eq!(msg, json!({ "role": "system", "content": "be brief" }));
    }

    #[test]
    fn tool_result_message_carries_its_call_id() {
        let mut m = message("tool", "42");
        m.tool_call_id = Some("call_1".to_string());
        let msg = convert_message(&m).unwrap();
        assert_eq!(msg["role"], "tool");
        assert_eq!(msg["tool_call_id"], "call_1");
    }

    #[test]
    fn assistant_tool_call_message_has_null_content() {
        let mut m = message("assistant", "");
        m.tool_calls = vec![ToolCall {
            id: "call_1".to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: "get_weather".to_string(),
                arguments: "{\"city\":\"Oslo\"}".to_string(),
            },
        }];
        let msg = convert_message(&m).unwrap();
        assert!(msg["content"].is_null());
        assert_eq!(msg["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            msg["tool_calls"][0]["function"]["arguments"],
            "{\"city\":\"Oslo\"}"
        );
    }

    #[test]
    fn images_become_content_parts() {
        let mut m = message("user", "what is this?");
        m.images = vec!["iVBORw0KGgo".to_string()];
        let msg = convert_message(&m).unwrap();
        assert_eq!(
            msg["content"][0],
            json!({ "type": "text", "text": "what is this?" })
        );
        assert_eq!(
            msg["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo"
        );
    }

    #[test]
    fn image_type_is_guessed_and_data_urls_pass_through() {
        assert!(
            image_data_url("/9j/4AAQ")
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );
        assert!(
            image_data_url("R0lGODlh")
                .unwrap()
                .starts_with("data:image/gif;base64,")
        );
        assert!(
            image_data_url("UklGRh4A")
                .unwrap()
                .starts_with("data:image/webp;base64,")
        );
        assert_eq!(
            image_data_url("data:image/png;base64,AAAA").unwrap(),
            "data:image/png;base64,AAAA"
        );
    }

    #[test]
    fn remote_and_non_image_urls_are_refused() {
        for bad in [
            "http://192.168.1.1/admin",
            "https://example.com/cat.png",
            "http://169.254.169.254/latest/meta-data/",
            "file:///etc/passwd",
            "ftp://host/x",
            "data:text/html;base64,PGh0bWw+",
            "data:image/svg+xml,<svg/>",
            "data:image/png;base64,",
            "data:image/png;base64,http://evil",
            "",
            "not base64!",
        ] {
            assert!(image_data_url(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn a_request_with_an_image_url_is_rejected_whole() {
        let mut m = message("user", "what is this?");
        m.images = vec!["http://10.0.0.1/internal".to_string()];
        assert!(build_chat_body(&request(vec![m]), true).is_err());
    }

    #[test]
    fn key_over_plain_http_is_detected_only_for_remote_hosts() {
        assert!(is_plain_http_to_remote_host("http://192.168.1.20:8080/v1"));
        assert!(is_plain_http_to_remote_host("http://gpu-box:8000/v1"));
        assert!(!is_plain_http_to_remote_host("http://localhost:8080/v1"));
        assert!(!is_plain_http_to_remote_host("http://127.0.0.1:8080/v1"));
        assert!(!is_plain_http_to_remote_host("http://[::1]:8080/v1"));
        assert!(!is_plain_http_to_remote_host("https://api.example.com/v1"));

        let keyed = |url: &str, key: Option<&str>| {
            OpenAiClient::new(url, key.map(str::to_string))
                .unwrap()
                .sends_key_over_plain_http()
        };
        assert!(keyed("http://192.168.1.20:8080/v1", Some("k")));
        assert!(!keyed("http://192.168.1.20:8080/v1", None));
        assert!(!keyed("http://localhost:8080/v1", Some("k")));
    }

    #[tokio::test]
    async fn a_failed_half_cancels_the_other_half_of_a_stream() {
        // The backend half never finishes on its own; the forwarding half fails,
        // as it does when the orchestrator disconnects.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_until_first_error(std::future::pending(), async {
                anyhow::bail!("orchestrator went away")
            }),
        )
        .await
        .expect("an abandoned stream must not hang");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn stream_forwarding_stops_the_producer_when_the_receiver_is_gone() {
        // Mirrors chat_stream: a producer that would run forever, and a forwarder
        // that owns the receiver and fails on its first frame.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<u32>(4);
        let produce = async move {
            loop {
                tx.send(1)
                    .await
                    .map_err(|_| anyhow::anyhow!("stream receiver closed"))?;
            }
        };
        let forward = async move {
            rx.recv().await;
            anyhow::bail!("write failed")
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_until_first_error(produce, forward),
        )
        .await
        .expect("an abandoned stream must not hang");
        assert!(result.is_err());
    }

    #[test]
    fn hostile_tool_call_indices_and_sizes_are_refused() {
        let mut acc = ToolCallAccumulator::default();
        assert!(
            acc.push(&[json!({ "index": 200000000u64, "function": { "name": "f" } })])
                .is_err()
        );
        let mut acc = ToolCallAccumulator::default();
        assert!(
            acc.push(&[json!({ "index": u64::MAX, "function": { "name": "f" } })])
                .is_err()
        );
        let mut acc = ToolCallAccumulator::default();
        let big = "x".repeat(MAX_TOOL_ARGUMENTS_BYTES + 1);
        assert!(
            acc.push(&[json!({ "index": 0, "function": { "name": "f", "arguments": big } })])
                .is_err()
        );
        let mut acc = ToolCallAccumulator::default();
        assert!(
            acc.push(&[json!({ "index": 63, "function": { "name": "f" } })])
                .is_ok()
        );
    }

    #[test]
    fn an_endless_stream_line_is_refused() {
        let mut sse = SseParser::default();
        let chunk = vec![b'a'; 64 * 1024];
        let mut failed = false;
        for _ in 0..32 {
            if sse.push(&chunk).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "a line with no newline must not grow without limit");
    }

    #[test]
    fn chat_body_disables_thinking_unless_requested() {
        let body = build_chat_body(&request(vec![message("user", "hi")]), false).unwrap();
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["stream"], false);
        assert!(body.get("stream_options").is_none());
        assert!(body.get("temperature").is_none());

        let mut req = request(vec![message("user", "hi")]);
        req.think = Some(true);
        req.temperature = Some(0.5);
        let body = build_chat_body(&req, true).unwrap();
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn tools_are_converted_and_invalid_ones_dropped() {
        let tool = |name: &str, parameters: &str| ToolDefinition {
            tool_type: "function".to_string(),
            function: ToolFunctionDef {
                name: name.to_string(),
                description: "d".to_string(),
                parameters: parameters.to_string(),
            },
        };
        let tools = convert_tools(&[
            tool("good", "{\"type\":\"object\",\"properties\":{}}"),
            tool("bad", "{not json"),
        ]);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "good");
        assert_eq!(tools[0]["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn sse_parser_handles_lines_split_across_chunks() {
        let mut sse = SseParser::default();
        assert!(sse.push(b"data: {\"a\"").unwrap().is_empty());
        assert_eq!(sse.push(b":1}\n\ndata: [DO").unwrap(), vec!["{\"a\":1}"]);
        assert_eq!(sse.push(b"NE]\r\n").unwrap(), vec!["[DONE]"]);
    }

    #[test]
    fn sse_parser_ignores_comments_and_other_fields() {
        let mut sse = SseParser::default();
        assert_eq!(
            sse.push(b": keep-alive\nevent: x\ndata:{\"b\":2}\n")
                .unwrap(),
            vec!["{\"b\":2}"]
        );
    }

    #[test]
    fn streamed_tool_calls_are_assembled_by_index() {
        let mut acc = ToolCallAccumulator::default();
        acc.push(&[json!({ "index": 0, "id": "call_a", "function": { "name": "get_weather", "arguments": "" } })]).unwrap();
        acc.push(&[json!({ "index": 0, "function": { "arguments": "{\"city\":" } })])
            .unwrap();
        acc.push(&[
            json!({ "index": 0, "function": { "arguments": "\"Oslo\"}" } }),
            json!({ "index": 1, "function": { "name": "now" } }),
        ])
        .unwrap();
        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].function.arguments, "{\"city\":\"Oslo\"}");
        assert!(calls[1].id.starts_with("call_"));
        assert_eq!(calls[1].function.arguments, "{}");
    }

    #[test]
    fn object_arguments_are_serialized() {
        let call = parse_tool_call(
            &json!({ "id": "x", "function": { "name": "f", "arguments": { "a": 1 } } }),
        )
        .unwrap();
        assert_eq!(call.function.arguments, "{\"a\":1}");
    }

    // ---- Live tests against a real OpenAI-compatible server. Ignored by default:
    //   COCOMPUTE_TEST_OPENAI_URL=http://host:8080/v1 COCOMPUTE_TEST_OPENAI_MODEL=name \
    //   [COCOMPUTE_TEST_OPENAI_API_KEY=...] cargo test -p cocompute_host -- --ignored live_

    fn live_client() -> (OpenAiClient, String) {
        let url =
            std::env::var("COCOMPUTE_TEST_OPENAI_URL").expect("set COCOMPUTE_TEST_OPENAI_URL");
        let model =
            std::env::var("COCOMPUTE_TEST_OPENAI_MODEL").expect("set COCOMPUTE_TEST_OPENAI_MODEL");
        let key = std::env::var("COCOMPUTE_TEST_OPENAI_API_KEY").ok();
        (OpenAiClient::new(&url, key).unwrap(), model)
    }

    fn weather_tool() -> ToolDefinition {
        ToolDefinition {
            tool_type: "function".to_string(),
            function: ToolFunctionDef {
                name: "get_weather".to_string(),
                description: "Get the current weather for a city".to_string(),
                parameters: r#"{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}"#
                    .to_string(),
            },
        }
    }

    async fn collect_stream(client: &OpenAiClient, req: ChatRequest) -> Vec<ChatStreamFrame> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        let body = build_chat_body(&req, true).expect("invalid request");
        client.stream_chat(body, tx).await.expect("stream failed");
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }
        frames
    }

    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server"]
    async fn live_lists_models() {
        let (client, model) = live_client();
        let models = client.list_models().await.unwrap();
        assert!(models.contains(&model), "{model} not in {models:?}");
    }

    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server"]
    async fn live_rejects_a_wrong_key_with_a_clear_error() {
        let url =
            std::env::var("COCOMPUTE_TEST_OPENAI_URL").expect("set COCOMPUTE_TEST_OPENAI_URL");
        let client = OpenAiClient::new(&url, Some("definitely-wrong".to_string())).unwrap();
        let err = client.list_models().await.unwrap_err().to_string();
        assert!(
            err.contains("HTTP 401") || err.contains("HTTP 403"),
            "{err}"
        );
    }

    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server"]
    async fn live_chat_returns_text_and_usage() {
        let (client, model) = live_client();
        let mut req = request(vec![message("user", "Reply with exactly the word: pong")]);
        req.model = model;
        let Response::Chat { result, metering } = client.chat(req).await.unwrap() else {
            panic!("expected a chat response");
        };
        assert!(
            result.message.content.to_lowercase().contains("pong"),
            "{:?}",
            result.message
        );
        assert!(
            metering.prompt_tokens > 0 && metering.completion_tokens > 0,
            "{metering:?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server"]
    async fn live_stream_emits_deltas_then_done() {
        let (client, model) = live_client();
        let mut req = request(vec![message("user", "Count from 1 to 5, digits only.")]);
        req.model = model;
        let frames = collect_stream(&client, req).await;

        let text: String = frames
            .iter()
            .filter_map(|f| match f {
                ChatStreamFrame::Delta(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.contains('5'), "{text:?}");
        assert!(
            !frames
                .iter()
                .any(|f| matches!(f, ChatStreamFrame::Thinking(_))),
            "thinking should be off by default"
        );
        match frames.last() {
            Some(ChatStreamFrame::Done(m)) => {
                assert!(m.prompt_tokens > 0 && m.completion_tokens > 0, "{m:?}")
            }
            other => panic!("last frame should be Done, got {other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server"]
    async fn live_stream_with_thinking_emits_thinking_frames() {
        let (client, model) = live_client();
        let mut req = request(vec![message("user", "What is 17 * 23? Think it through.")]);
        req.model = model;
        req.think = Some(true);
        let frames = collect_stream(&client, req).await;
        assert!(
            frames
                .iter()
                .any(|f| matches!(f, ChatStreamFrame::Thinking(_)))
        );
        assert!(matches!(frames.last(), Some(ChatStreamFrame::Done(_))));
    }

    #[tokio::test]
    #[ignore = "needs a live OpenAI-compatible server"]
    async fn live_tool_call_round_trip() {
        let (client, model) = live_client();
        let question = message("user", "What is the weather in Oslo? Use the tool.");

        // Streaming: the call arrives in fragments and is assembled into one frame.
        let mut req = request(vec![question.clone()]);
        req.model = model.clone();
        req.tools = vec![weather_tool()];
        let frames = collect_stream(&client, req).await;
        let calls = frames
            .iter()
            .find_map(|f| match f {
                ChatStreamFrame::ToolCalls(c) => Some(c.clone()),
                _ => None,
            })
            .expect("no tool call frame");
        assert_eq!(calls[0].function.name, "get_weather");
        let args: Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
        assert_eq!(args["city"].as_str().unwrap().to_lowercase(), "oslo");

        // Non-streaming gives the same call.
        let mut req = request(vec![question.clone()]);
        req.model = model.clone();
        req.tools = vec![weather_tool()];
        let Response::Chat { result, .. } = client.chat(req).await.unwrap() else {
            panic!("expected a chat response");
        };
        assert_eq!(result.message.tool_calls[0].function.name, "get_weather");

        // Feed the tool result back and get a final answer that uses it.
        let mut assistant = message("assistant", "");
        assistant.tool_calls = calls.clone();
        let mut tool = message("tool", "{\"temperature_c\": -7, \"conditions\": \"snow\"}");
        tool.tool_call_id = Some(calls[0].id.clone());
        let mut req = request(vec![question, assistant, tool]);
        req.model = model;
        req.tools = vec![weather_tool()];
        let Response::Chat { result, .. } = client.chat(req).await.unwrap() else {
            panic!("expected a chat response");
        };
        assert!(result.message.content.contains('7'), "{:?}", result.message);
    }
}
