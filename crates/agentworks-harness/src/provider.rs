//! The model boundary. [`ModelPort`] is the only interface the rest of the
//! harness sees; every Rig type stays inside this module so a Rig upgrade, or
//! a different provider library, changes one file.
use crate::history::{Item, Part};
use futures::{StreamExt, future::BoxFuture};
use rig_core::{
    catalog::{Catalog, Connector, ModelSpec},
    completion::{
        CompletionRequest, ToolDefinition,
        message::{
            AssistantContent, AssistantMessage, CallId, DocumentSourceKind, Image, ImageMediaType,
            Message, MimeType, ToolName, ToolResultContent, UserContent,
        },
        options::{CacheRetention, Effort as RigEffort, GenerationOptions},
        request::FinishReason,
    },
    driver::DynModel,
    error::ProviderError,
    http_client::{DynHttpClient, Exchange, HttpMiddleware},
    operation::Completion,
    providers::{openai::OpenAIConfig, registry::ConnectOptions},
    streaming::{Item as StreamItem, PartKind, StreamEvent},
    wasm_compat::WasmBoxedFuture,
};
use serde_json::Value;
use std::{
    fmt,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc::UnboundedSender;

/// A tool the model may call.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "max" => Self::Max,
            _ => return None,
        })
    }
}

/// One request: the whole conversation, sent append-only so the provider's
/// prompt cache keeps matching.
pub struct TurnRequest<'a> {
    pub system: &'a str,
    pub items: &'a [Item],
    pub tools: &'a [ToolSpec],
    pub effort: Option<Effort>,
    pub max_tokens: Option<u64>,
    /// Routes the provider's prompt cache; stable for a session.
    pub cache_key: Option<&'a str>,
    /// The id the reply gets.
    pub message_id: &'a str,
}

/// What streams out of a reply while it is produced.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Text(String),
    Reasoning(String),
    ToolCall { name: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    /// US dollars, when the provider or the catalog prices the call.
    pub cost: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Finish {
    Stop,
    ToolCalls,
    Length,
    Other(String),
}

/// A finished reply: the assistant item to append, and its accounting.
#[derive(Clone, Debug)]
pub struct Reply {
    pub item: Item,
    pub usage: Usage,
    pub finish: Finish,
}

/// A failed model call, and what it says about trying again.
#[derive(Clone, Debug, Default)]
pub struct Error {
    message: String,
    /// A transient failure (rate limit, overload, dropped connection).
    pub retryable: bool,
    /// The wait the provider asked for.
    pub retry_after: Option<Duration>,
    /// The request did not fit the model's context window.
    pub overflow: bool,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

fn error(e: impl fmt::Display) -> Error {
    Error::new(e.to_string())
}

fn provider_error(e: ProviderError) -> Error {
    let report = e.report();
    Error {
        message: e.to_string(),
        retryable: e.is_retryable(),
        retry_after: report.retry_after(SystemTime::now()),
        overflow: report.is_context_overflow(),
    }
}

/// How [`RigModel::endpoint`] names its models.
pub const ENDPOINT_PREFIX: &str = "endpoint/";

/// The models an OpenAI-compatible endpoint lists at `<base_url>/models`,
/// with the context window each reports, if any (`context_length` from
/// llama.cpp and OpenRouter, `max_model_len` from vLLM).
pub async fn endpoint_models(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<(String, Option<u64>)>, Error> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(15));
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|_| Error::new(format!("{url} could not be reached")))?;
    if !response.status().is_success() {
        return Err(Error::new(format!("{url} answered {}", response.status())));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| Error::new(format!("{url} did not answer with JSON")))?;
    Ok(listed_models(&body))
}

fn listed_models(body: &Value) -> Vec<(String, Option<u64>)> {
    let mut models: Vec<(String, Option<u64>)> = body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let window = ["context_length", "max_model_len"]
                .iter()
                .find_map(|key| m[*key].as_u64())
                .filter(|n| *n > 0);
            Some((m["id"].as_str()?.to_owned(), window))
        })
        .collect();
    models.sort();
    models.dedup_by(|a, b| a.0 == b.0);
    models
}

/// A model the harness can run turns against.
pub trait ModelPort: Send + Sync {
    /// `vendor/model`.
    fn name(&self) -> &str;
    /// The context window in tokens, when the catalog knows it.
    fn context_window(&self) -> Option<u64>;
    /// Whether the model reads images, when the catalog knows.
    fn accepts_images(&self) -> Option<bool> {
        None
    }
    /// Send one request. Events stream to `events` as they arrive; dropping
    /// the returned future cancels the request.
    fn turn(
        &self,
        request: &TurnRequest<'_>,
        events: UnboundedSender<Event>,
    ) -> Result<BoxFuture<'static, Result<Reply, Error>>, Error>;
}

/// Where and how to reach a model, beyond its `vendor/model` reference.
#[derive(Clone, Debug, Default)]
pub struct Connection {
    /// Overrides the key the environment would supply.
    pub api_key: Option<String>,
    /// The ChatGPT account for subscription access.
    pub account_id: Option<String>,
    /// An OpenAI-compatible or self-hosted endpoint.
    pub base_url: Option<String>,
    /// Called with every reply's headers, such as ChatGPT's rate limits.
    pub on_response: Option<ResponseObserver>,
}

/// Something that reads response headers.
#[derive(Clone)]
pub struct ResponseObserver(pub Arc<dyn Fn(&http::HeaderMap) + Send + Sync>);

impl fmt::Debug for ResponseObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResponseObserver")
    }
}

/// Rig HTTP middleware that hands each reply's headers to an observer,
/// errors (such as a 429's) included, before the body is read.
struct Observe(ResponseObserver);

impl HttpMiddleware for Observe {
    fn after_response<'a>(
        &'a self,
        _exchange: Exchange<'a>,
        _status: http::StatusCode,
        headers: &'a http::HeaderMap,
    ) -> WasmBoxedFuture<'a, rig_core::http_client::Result<()>> {
        (self.0.0)(headers);
        Box::pin(async { Ok(()) })
    }
}

/// A model a session can pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    /// What the session's model option names it by.
    pub value: String,
    /// `vendor/model`, as [`RigModel::connect`] takes it.
    pub reference: String,
    pub name: String,
    /// The context window, when the catalog does not know it but the
    /// provider said.
    pub context_window: Option<u64>,
}

impl ModelInfo {
    fn of(spec: &ModelSpec, bare: bool) -> Self {
        let reference = format!("{}/{}", spec.provider.vendor(), spec.id);
        Self {
            value: if bare {
                spec.id.clone()
            } else {
                reference.clone()
            },
            reference,
            name: spec.display_name.clone(),
            context_window: None,
        }
    }
}

/// The tool-calling models a session can pick. Bound to a ChatGPT sign-in,
/// it is the ChatGPT plan's models, named by their bare ids as the sign-in's
/// profile names them. Otherwise it is the models of providers with a key in
/// the environment, named `vendor/model`; local servers that need no key are
/// left out, since the catalog lists models they may not have installed.
pub fn available_models(chatgpt: bool) -> Vec<ModelInfo> {
    if chatgpt {
        return Catalog::builtin()
            .iter()
            .filter(|spec| spec.provider.vendor() == "chatgpt" && spec.tools && !spec.deprecated)
            .map(|spec| ModelInfo::of(spec, true))
            .collect();
    }
    let mut seen = std::collections::HashSet::new();
    Connector::default()
        .reachable()
        .into_iter()
        .filter(|spec| !spec.deprecated && spec.provider.requires_credential())
        .map(|spec| ModelInfo::of(spec, false))
        .filter(|model| seen.insert(model.reference.clone()))
        .collect()
}

/// A model reached through Rig.
pub struct RigModel {
    name: String,
    model: DynModel<Completion>,
    context_window: Option<u64>,
    /// Set when the model takes an explicit cache retention; others, such as
    /// the ChatGPT backend, cache on their own and reject the option.
    cache: Option<CacheRetention>,
    /// Whether the model takes a prompt-cache routing key.
    cache_key: bool,
}

impl RigModel {
    /// Connect to `reference` (`anthropic/claude-sonnet-5-5`, `openai/gpt-5.5`,
    /// `chatgpt/gpt-5.5`, `ollama/llama3`, ...), with keys from the environment
    /// unless `connection` supplies them.
    pub fn connect(reference: &str, connection: &Connection) -> Result<Self, Error> {
        let mut http = DynHttpClient::new(rig_reqwest::ReqwestClient::default());
        if let Some(observer) = &connection.on_response {
            http = http.with_middleware(Observe(observer.clone()));
        }
        let mut options = ConnectOptions::new().http(http);
        if let Some(key) = &connection.api_key {
            options = options.api_key(key.clone());
        }
        if let Some(account) = &connection.account_id {
            options = options.account_id(account.clone());
        }
        if let Some(url) = &connection.base_url {
            options = options.base_url(url.clone());
        }
        let model = Catalog::builtin()
            .connect_with(reference, options)
            .map_err(error)?;
        Ok(Self::wrap(reference, model))
    }

    /// `model` at an OpenAI-compatible endpoint, over Chat Completions, with
    /// the context window the endpoint reported for it.
    pub fn endpoint(
        base_url: &str,
        api_key: Option<&str>,
        model: &str,
        context_window: Option<u64>,
    ) -> Self {
        let mut config = OpenAIConfig::new(api_key.unwrap_or_default().to_owned());
        config.base_url = base_url.trim_end_matches('/').to_owned();
        let connected = config
            .connect(rig_reqwest::ReqwestClient::default())
            .chat(model)
            .erase();
        let mut wrapped = Self::wrap(&format!("{ENDPOINT_PREFIX}{model}"), connected);
        wrapped.context_window = wrapped.context_window.or(context_window);
        wrapped
    }

    fn wrap(reference: &str, model: DynModel<Completion>) -> Self {
        let context_window = model
            .spec()
            .and_then(|spec| spec.context_window)
            .map(u64::from);
        // A dry run, nothing sent: does this model take an explicit retention?
        let probe = CompletionRequest::new("probe").cache(CacheRetention::Short);
        let cache = model.check(&probe).is_ok().then_some(CacheRetention::Short);
        let probe = CompletionRequest::new("probe")
            .options(GenerationOptions::default().cache_key("probe"));
        let cache_key = model.check(&probe).is_ok();
        Self {
            name: reference.to_owned(),
            model,
            context_window,
            cache,
            cache_key,
        }
    }
}

impl ModelPort for RigModel {
    fn name(&self) -> &str {
        &self.name
    }

    fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    fn accepts_images(&self) -> Option<bool> {
        self.model.spec().map(|spec| spec.input.image)
    }

    fn turn(
        &self,
        request: &TurnRequest<'_>,
        events: UnboundedSender<Event>,
    ) -> Result<BoxFuture<'static, Result<Reply, Error>>, Error> {
        let message_id = request.message_id.to_owned();
        let request = build_request(request, self.cache, self.cache_key)?;
        let mut stream = self.model.stream(request).map_err(provider_error)?;
        Ok(Box::pin(async move {
            while let Some(item) = stream.next().await {
                let event = match item.map_err(provider_error)? {
                    StreamItem::Event(StreamEvent::Text { text, .. }) => Event::Text(text),
                    StreamItem::Event(StreamEvent::Reasoning { text, .. }) => {
                        Event::Reasoning(text)
                    }
                    StreamItem::Event(StreamEvent::Start {
                        kind: PartKind::ToolCall,
                        name: Some(name),
                        ..
                    }) => Event::ToolCall {
                        name: name.as_str().to_owned(),
                    },
                    _ => continue,
                };
                // A closed receiver means nobody is watching; keep reading.
                let _ = events.send(event);
            }
            let response = stream.finish().await.map_err(provider_error)?;
            let finish = match response.finish_reason() {
                Some(FinishReason::ToolCalls) => Finish::ToolCalls,
                Some(FinishReason::Length) => Finish::Length,
                Some(FinishReason::Stop) | None => Finish::Stop,
                Some(other) => Finish::Other(format!("{other:?}")),
            };
            let usage = &response.usage;
            let usage = Usage {
                input: usage.input_tokens.unwrap_or(0),
                output: usage.output_tokens.unwrap_or(0),
                cache_read: usage.cached_input_tokens.unwrap_or(0),
                cache_write: usage.cache_creation_input_tokens.unwrap_or(0),
                reasoning: usage.reasoning_tokens.unwrap_or(0),
                cost: usage.cost.map(|cost| cost.total),
            };
            let parts = response.choice.iter().filter_map(to_part).collect();
            let native = match response.message() {
                Some(message) => Some(serde_json::to_value(message).map_err(error)?),
                None => None,
            };
            Ok(Reply {
                item: Item::Assistant {
                    id: message_id,
                    parts,
                    native,
                },
                usage,
                finish,
            })
        }))
    }
}

fn to_part(content: &AssistantContent) -> Option<Part> {
    Some(match content {
        AssistantContent::Text(text) => Part::Text {
            text: text.text.clone(),
        },
        AssistantContent::Reasoning(reasoning) => Part::Reasoning {
            text: reasoning.text.clone(),
        },
        AssistantContent::ToolCall(call) => Part::ToolCall {
            id: call.id.wire().into_owned(),
            name: call.function.name.as_str().to_owned(),
            arguments: Value::Object(call.function.arguments.clone()),
        },
        _ => return None,
    })
}

fn build_request(
    request: &TurnRequest<'_>,
    cache: Option<CacheRetention>,
    cache_key: bool,
) -> Result<CompletionRequest, Error> {
    let messages = to_messages(request.system, request.items)?;
    let Some(last) = messages.last().cloned() else {
        return Err(error("the conversation is empty"));
    };
    let mut rig = CompletionRequest::new(last);
    if let Some(cache) = cache {
        rig = rig.cache(cache);
    }
    if cache_key && let Some(key) = request.cache_key {
        let options = std::mem::take(&mut rig.options).cache_key(key);
        rig = rig.options(options);
    }
    rig.chat_history = messages;
    rig = rig.max_tokens(request.max_tokens);
    if let Some(effort) = request.effort {
        rig = rig.reasoning(match effort {
            Effort::Low => RigEffort::Low,
            Effort::Medium => RigEffort::Medium,
            Effort::High => RigEffort::High,
            Effort::Max => RigEffort::Max,
        });
    }
    let tools = request
        .tools
        .iter()
        .map(|tool| {
            Ok(ToolDefinition {
                name: tool_name(&tool.name)?,
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
                annotations: Default::default(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(rig.tools(tools))
}

fn tool_name(name: &str) -> Result<ToolName, Error> {
    ToolName::new(name).map_err(|_| error("a tool name is empty"))
}

/// Our items as Rig messages. Consecutive user-side items (tool results,
/// notes, typed text) share one user message, tool results first, as
/// Anthropic requires.
fn to_messages(system: &str, items: &[Item]) -> Result<Vec<Arc<Message>>, Error> {
    let mut messages = vec![Arc::new(Message::system(system))];
    let mut results: Vec<UserContent> = Vec::new();
    let mut texts: Vec<UserContent> = Vec::new();
    let flush = |messages: &mut Vec<Arc<Message>>,
                 results: &mut Vec<UserContent>,
                 texts: &mut Vec<UserContent>| {
        if results.is_empty() && texts.is_empty() {
            return;
        }
        let mut content = std::mem::take(results);
        content.append(texts);
        messages.push(Arc::new(Message::User { content }));
    };
    for item in items {
        match item {
            Item::User { text } | Item::Note { text } => texts.push(UserContent::text(text)),
            Item::Image { media_type, data } => texts.push(UserContent::Image(Image {
                data: DocumentSourceKind::base64(data),
                media_type: ImageMediaType::from_mime_type(media_type),
                ..Image::default()
            })),
            Item::Summary { text, replaced } => texts.push(UserContent::text(format!(
                "<context-summary replaced-items=\"{replaced}\">\n{text}\n</context-summary>"
            ))),
            Item::ToolResult {
                call_id,
                name,
                output,
                is_error,
            } => {
                let UserContent::ToolResult(mut result) = UserContent::tool_result(
                    CallId::from_wire(call_id.clone()),
                    tool_name(name)?,
                    vec![ToolResultContent::text(output.clone())],
                ) else {
                    unreachable!("tool_result builds a tool result");
                };
                result.is_error = *is_error;
                results.push(UserContent::ToolResult(result));
            }
            Item::Session { .. } | Item::Settings { .. } => {}
            Item::Assistant { parts, native, .. } => {
                flush(&mut messages, &mut results, &mut texts);
                messages.push(Arc::new(assistant_message(parts, native.as_ref())?));
            }
        }
    }
    flush(&mut messages, &mut results, &mut texts);
    Ok(messages)
}

/// The provider's own form when we have it; otherwise a canonical rebuild.
/// A rebuilt reply leaves reasoning out: without its signature or encrypted
/// form, providers reject it.
fn assistant_message(parts: &[Part], native: Option<&Value>) -> Result<Message, Error> {
    if let Some(native) = native
        && let Ok(message @ Message::Assistant(_)) = serde_json::from_value(native.clone())
    {
        return Ok(message);
    }
    let content = parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } => Some(Ok(AssistantContent::text(text))),
            Part::Reasoning { .. } => None,
            Part::ToolCall {
                id,
                name,
                arguments,
            } => Some(
                tool_name(name)
                    .map(|name| AssistantContent::tool_call(id.clone(), name, arguments.clone())),
            ),
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(Message::Assistant(AssistantMessage::new(content)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call_items() -> Vec<Item> {
        vec![
            Item::User {
                text: "list".into(),
            },
            Item::Assistant {
                id: String::new(),
                parts: vec![
                    Part::Reasoning { text: "hmm".into() },
                    Part::ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "ls"}),
                    },
                    Part::ToolCall {
                        id: "c2".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "pwd"}),
                    },
                ],
                native: None,
            },
            Item::ToolResult {
                call_id: "c1".into(),
                name: "bash".into(),
                output: "a".into(),
                is_error: false,
            },
            Item::ToolResult {
                call_id: "c2".into(),
                name: "bash".into(),
                output: "/tmp".into(),
                is_error: true,
            },
            Item::Note {
                text: "[meter]".into(),
            },
        ]
    }

    #[test]
    fn endpoint_listings_carry_their_context_windows() {
        let body = json!({"data": [
            {"id": "Qwen4-35B-A3B", "context_length": 1048576},
            {"id": "vllm-model", "max_model_len": 32768},
            {"id": "bare"},
            {"id": "bare"},
            {"object": "no id"},
        ]});
        assert_eq!(
            listed_models(&body),
            [
                ("Qwen4-35B-A3B".to_owned(), Some(1048576)),
                ("bare".to_owned(), None),
                ("vllm-model".to_owned(), Some(32768)),
            ]
        );
    }

    #[test]
    fn images_travel_with_their_prompt() {
        let items = [
            Item::User {
                text: "what is this?".into(),
            },
            Item::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        ];
        let messages = to_messages("sys", &items).unwrap();
        assert_eq!(messages.len(), 2);
        let Message::User { content } = &*messages[1] else {
            panic!("expected one user message");
        };
        assert!(matches!(&content[0], UserContent::Text(t) if t.text == "what is this?"));
        let UserContent::Image(image) = &content[1] else {
            panic!("expected the image after the text");
        };
        assert_eq!(image.data, DocumentSourceKind::base64("iVBORw0KGgo="));
        assert_eq!(image.media_type, Some(ImageMediaType::PNG));
    }

    #[test]
    fn groups_user_side_items_with_tool_results_first() {
        let messages = to_messages("sys", &call_items()).unwrap();
        assert_eq!(messages.len(), 4);
        assert!(matches!(&*messages[0], Message::System { content } if content == "sys"));
        let Message::User { content } = &*messages[3] else {
            panic!("expected the results as one user message");
        };
        assert!(matches!(content[0], UserContent::ToolResult(_)));
        assert!(matches!(&content[1], UserContent::ToolResult(r) if r.is_error));
        assert!(matches!(content[2], UserContent::Text(_)));
    }

    #[test]
    fn rebuilt_reply_drops_unsigned_reasoning() {
        let messages = to_messages("sys", &call_items()).unwrap();
        let Message::Assistant(reply) = &*messages[2] else {
            panic!("expected the assistant reply");
        };
        assert_eq!(reply.content.len(), 2);
        assert!(
            reply
                .content
                .iter()
                .all(|part| matches!(part, AssistantContent::ToolCall(_)))
        );
    }

    #[test]
    fn native_reply_is_replayed_unchanged() {
        let native = Message::Assistant(AssistantMessage::new(vec![
            AssistantContent::reasoning("signed"),
            AssistantContent::text("done"),
        ]));
        let items = vec![
            Item::User { text: "hi".into() },
            Item::Assistant {
                id: String::new(),
                parts: vec![Part::Text {
                    text: "edited".into(),
                }],
                native: Some(serde_json::to_value(&native).unwrap()),
            },
        ];
        let messages = to_messages("sys", &items).unwrap();
        assert_eq!(*messages[2], native);
    }
}
