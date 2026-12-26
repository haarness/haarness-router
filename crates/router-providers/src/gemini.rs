use std::collections::{BTreeMap, HashMap, HashSet};

use async_stream::try_stream;
use async_trait::async_trait;
use futures::StreamExt;
use router_core::{
    Capabilities, EventStream, ProviderAdapter, ProviderConfig, ProviderEvent, ProviderStream,
    RouterError,
};
use router_protocol::{ChatCompletionRequest, Message, MessageContent, Usage};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    attachment::prepare_pdf_fallback,
    sse::{request_error, upstream_failure, upstream_request_id},
    transport::ProviderTransport,
};

/// Google API keys (`AIza…`, and `AQ.…` for keys bound to a service account)
/// travel in `x-goog-api-key`. Google refuses them as a Bearer token, so only
/// an OAuth access token is ever sent as one, whatever `auth_header` says.
pub(crate) fn google_api_key(key: &str) -> bool {
    key.starts_with("AIza") || key.starts_with("AQ.")
}

/// Whether `key` goes in `Authorization: Bearer` rather than `x-goog-api-key`.
pub(crate) fn sends_bearer(config: &ProviderConfig, key: &str) -> bool {
    config.auth_header.as_deref() == Some("authorization") && !google_api_key(key)
}

/// Whether `base_url` is Vertex's publisher endpoint without a project
/// (`…/v1/publishers/google`), which an API key reaches on its own.
pub(crate) fn project_less_vertex(base_url: &str) -> bool {
    url::Url::parse(base_url).is_ok_and(|url| {
        let path = url.path().trim_end_matches('/');
        path.ends_with("/publishers/google") && !path.contains("/projects/")
    })
}

/// The project-less publisher endpoint `base_url` in `project`'s global
/// location: `…/v1/projects/<project>/locations/global/publishers/google`.
pub(crate) fn vertex_global_base(base_url: &str, project: &str) -> Option<String> {
    let mut url = url::Url::parse(base_url).ok()?;
    let prefix = url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/publishers/google")?
        .to_owned();
    url.set_path(&format!(
        "{prefix}/projects/{project}/locations/global/publishers/google"
    ));
    Some(url.to_string())
}

/// The project Vertex named when it did not find a model in one of the
/// project's regional locations. Its 404 reads (checked 2026-11-19) "Publisher
/// model `projects/<number>/locations/<region>/publishers/google/models/<model>`
/// was not found or your project does not have access to it."
pub(crate) fn regional_miss(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let message = value.pointer("/error/message")?.as_str()?;
    let path = message.strip_prefix("Publisher model `projects/")?;
    let (project, path) = path.split_once('/')?;
    let (location, path) = path.strip_prefix("locations/")?.split_once('/')?;
    let named = path.starts_with("publishers/google/models/") && message.contains("was not found");
    let project_id = !project.is_empty()
        && project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    (named && project_id && location != "global").then(|| project.to_owned())
}

/// Keys whose global-location models are remembered at most. A router that
/// takes callers' own keys starts over rather than grow without bound.
const VERTEX_GLOBAL_KEYS: usize = 256;

/// The models a key reaches on Vertex only in its project's global location.
/// An API key at the project-less publisher endpoint is served from one of
/// its project's regional locations, where the newest Gemini models may not
/// exist (Gemini 4 Neon, Hydrogen and Carbon did not in asia-southeast1 on
/// 2026-11-19), while the same key reaches them in the project's global
/// location. Only Vertex's 404 names the project, so a model it was not found
/// for is asked for once more there, and when that answers, later requests
/// for it go there directly. Other models stay where the endpoint serves them.
/// Keys are held by a hash, never as they are.
#[derive(Default)]
pub(crate) struct VertexGlobal(std::sync::Mutex<HashMap<u64, (String, HashSet<String>)>>);

impl VertexGlobal {
    fn slot(key: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
    }

    /// The project whose global location serves `model` to `key`, once a
    /// request found it there.
    pub(crate) fn project(&self, key: &str, model: &str) -> Option<String> {
        let known = self.0.lock().ok()?;
        let (project, models) = known.get(&Self::slot(key))?;
        models.contains(model).then(|| project.clone())
    }

    pub(crate) fn remember(&self, key: &str, project: &str, model: &str) {
        let Ok(mut known) = self.0.lock() else {
            return;
        };
        let slot = Self::slot(key);
        if known.len() >= VERTEX_GLOBAL_KEYS && !known.contains_key(&slot) {
            known.clear();
        }
        let entry = known
            .entry(slot)
            .or_insert_with(|| (project.to_owned(), HashSet::new()));
        if entry.0 != project {
            *entry = (project.to_owned(), HashSet::new());
        }
        entry.1.insert(model.to_owned());
    }
}

pub struct GeminiAdapter {
    transport: ProviderTransport,
    base_url: String,
    /// `auth_header = "authorization"`: access tokens go as Bearer tokens.
    bearer_auth: bool,
    /// Reasoning levels per model from the last successful catalog read.
    levels: std::sync::RwLock<HashMap<String, Vec<String>>>,
    /// With a key at Vertex's project-less endpoint: see [`VertexGlobal`].
    vertex_global: VertexGlobal,
}

impl GeminiAdapter {
    pub fn new(config: &ProviderConfig) -> Result<Self, RouterError> {
        Ok(Self {
            transport: ProviderTransport::new(config)?,
            base_url: config.effective_base_url()?,
            bearer_auth: config.auth_header.as_deref() == Some("authorization"),
            levels: std::sync::RwLock::default(),
            vertex_global: VertexGlobal::default(),
        })
    }
}

#[async_trait]
impl ProviderAdapter for GeminiAdapter {
    async fn discover_models(
        &self,
        config: &ProviderConfig,
        api_key: Option<&SecretString>,
    ) -> Option<Vec<router_protocol::ModelObject>> {
        let models =
            crate::models::discover_remembering(config, api_key, &self.vertex_global).await?;
        let levels = models
            .iter()
            .filter_map(|model| {
                let levels = model.metadata.get("reasoning_efforts")?.as_array()?;
                let levels = levels
                    .iter()
                    .filter_map(|level| level.as_str().map(str::to_owned))
                    .collect();
                Some((model.id.clone(), levels))
            })
            .collect();
        if let Ok(mut known) = self.levels.write() {
            *known = levels;
        }
        Some(models)
    }

    async fn stream(
        &self,
        model: &str,
        request: ChatCompletionRequest,
        capabilities: Capabilities,
        api_key: Option<&SecretString>,
        cancel: CancellationToken,
    ) -> Result<EventStream, RouterError> {
        Ok(self
            .open_stream(model, request, capabilities, api_key, cancel)
            .await?
            .events)
    }

    async fn open_stream(
        &self,
        model: &str,
        mut request: ChatCompletionRequest,
        capabilities: Capabilities,
        api_key: Option<&SecretString>,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, RouterError> {
        let key = api_key.ok_or_else(|| RouterError::unavailable("provider API key is missing"))?;
        prepare_pdf_fallback(&mut request, capabilities).await?;
        // The router target, not a public alias, determines thinking syntax.
        request.model = model.to_owned();
        let levels = self
            .levels
            .read()
            .ok()
            .and_then(|known| known.get(model).cloned());
        let body = gemini_request_with_levels(&request, levels.as_deref())?;
        let bearer = self.bearer_auth && !google_api_key(key.expose_secret());
        let send = |base: &str| {
            let url = format!(
                "{}/models/{model}:streamGenerateContent?alt=sse",
                base.trim_end_matches('/')
            );
            let request = self.transport.client().post(url);
            let request = if bearer {
                request.bearer_auth(key.expose_secret())
            } else {
                request.header("x-goog-api-key", key.expose_secret())
            };
            request.json(&body).send()
        };
        // A key at Vertex's project-less endpoint may find a model only in its
        // project's global location (see [`VertexGlobal`]).
        let key_only_vertex = !bearer && project_less_vertex(&self.base_url);
        let global = key_only_vertex
            .then(|| self.vertex_global.project(key.expose_secret(), model))
            .flatten()
            .and_then(|project| vertex_global_base(&self.base_url, &project));
        let mut response = send(global.as_deref().unwrap_or(&self.base_url))
            .await
            .map_err(request_error)?;
        if key_only_vertex && global.is_none() && response.status() == http::StatusCode::NOT_FOUND {
            let bytes = self.transport.error_body(&mut response).await;
            let Some((project, global)) = regional_miss(&bytes).and_then(|project| {
                let global = vertex_global_base(&self.base_url, &project)?;
                Some((project, global))
            }) else {
                return Err(upstream_failure(
                    response.status(),
                    response.headers(),
                    &bytes,
                ));
            };
            response = send(&global).await.map_err(request_error)?;
            if response.status().is_success() {
                self.vertex_global
                    .remember(key.expose_secret(), &project, model);
            }
        }
        let response = self.transport.checked(response).await?;
        let upstream_request_id = upstream_request_id(response.headers());
        let mut source = self.transport.sse(response, cancel);
        let writes_uncounted = writes_cache_uncounted(model);
        let events = Box::pin(try_stream! {
            // Gemini sends complete calls, but different calls may arrive in different
            // SSE events. Part positions reset in each event and are not tool indexes.
            let mut tool_indexes: BTreeMap<u32, u32> = BTreeMap::new();
            while let Some(event) = source.next().await {
                let event = event?;
                if let Some(error) = event.get("error") {
                    let status = error.get("status").and_then(Value::as_str).unwrap_or("UNKNOWN");
                    Err(RouterError::upstream(http::StatusCode::BAD_GATEWAY, format!("Gemini stream returned {status}"))
                        .with_upstream_detail(router_core::detail::from_error_value(&event)))?;
                }
                if let Some(usage) = event.get("usageMetadata") {
                    yield ProviderEvent::Usage(gemini_usage(usage, writes_uncounted));
                }
                let Some(candidates) = event.get("candidates").and_then(Value::as_array) else { continue; };
                for candidate in candidates {
                    let index = candidate
                        .get("index")
                        .and_then(Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok())
                        .unwrap_or(0);
                    if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                                    yield ProviderEvent::ReasoningDelta { index, text: text.into() };
                                } else {
                                    yield ProviderEvent::TextDelta { index, text: text.into() };
                                }
                            }
                            if let Some(call) = part.get("functionCall") {
                                let next_index = tool_indexes.entry(index).or_default();
                                let tool_index = *next_index;
                                *next_index += 1;
                                let id = call.get("id").and_then(Value::as_str)
                                    .filter(|id| !id.is_empty())
                                    .map_or_else(|| format!("call_{}", Uuid::now_v7()), str::to_owned);
                                if let Some(signature) = part.get("thoughtSignature").and_then(Value::as_str) {
                                    yield ProviderEvent::ReasoningDetail { index, detail: json!({
                                        "type": "reasoning.encrypted", "format": "google-gemini-v1",
                                        "index": tool_index, "id": id, "data": signature
                                    }) };
                                }
                                yield ProviderEvent::ToolCallDelta {
                                    choice_index: index,
                                    tool_index,
                                    id: Some(id),
                                    kind: "function".into(),
                                    name: call.get("name").and_then(Value::as_str).map(str::to_owned),
                                    arguments: Some(call.get("args").cloned().unwrap_or_else(|| json!({})).to_string()),
                                };
                            } else if let Some(signature) = part.get("thoughtSignature").and_then(Value::as_str) {
                                // Keep signed non-call parts distinct from call signatures.
                                yield ProviderEvent::ReasoningDetail { index, detail: json!({
                                    "type": "reasoning.encrypted", "format": "google-gemini-v1",
                                    "id": format!("part_{}", Uuid::now_v7()), "data": signature,
                                    "part": part
                                }) };
                            }
                        }
                    }
                    if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                        let reason = if reason == "STOP" && tool_indexes.get(&index).copied().unwrap_or(0) > 0 {
                            "tool_calls"
                        } else { normalize_finish(reason) };
                        yield ProviderEvent::Finish { index, reason: reason.into() };
                    }
                }
            }
        });
        Ok(ProviderStream {
            events,
            upstream_request_id,
        })
    }
}

/// Whether Google bills cache writes for `model` without counting them:
/// from 2027-01-12, "cache writes on all Gemini 4 models cost 1.25x your
/// service tier's base input rate" (its pricing page, 2026-12-21), while a
/// response's usage names only the tokens read from the cache. Helium
/// (`gemini-helium`) is one of them: Google's own model list names
/// `gemini-4-helium` "Gemini 4 Helium", and `gemini-helium` answers as it.
fn writes_cache_uncounted(model: &str) -> bool {
    const GEMINI_4_ELEMENTS: [&str; 5] = ["hydrogen", "helium", "carbon", "neon", "argon"];
    let name = model.rsplit('/').next().unwrap_or(model);
    name.strip_prefix("gemini-")
        .is_some_and(|rest| GEMINI_4_ELEMENTS.contains(&rest.split('-').next().unwrap_or_default()))
        || crate::models::gemini_generation(model).is_some_and(|generation| generation >= 4)
}

/// The fewest prompt tokens a Gemini 4 request is cached at: "Requests need
/// at least 4,096 input tokens on Gemini 4 and Gemini 3 models" (Google's
/// caching page, 2026-12-21). A shorter one writes nothing.
const GEMINI_4_MIN_CACHED_PROMPT: u64 = 4_096;

/// A Gemini usage report in Chat Completions' terms. Where writes go
/// uncounted (see [`writes_cache_uncounted`]), every prompt token not read
/// from the cache of a prompt long enough to be cached is reported as
/// written (`cache_creation_input_tokens`): Google writes no more than
/// those, so a request is never billed below what Google charges for it.
/// Until writes cost more, the price table's write rate is the input rate.
fn gemini_usage(usage: &Value, writes_uncounted: bool) -> Usage {
    let input = usage["promptTokenCount"].as_u64().unwrap_or(0);
    let thoughts = usage["thoughtsTokenCount"].as_u64().unwrap_or(0);
    // Gemini reports thoughts separately from candidates. OpenAI-compatible
    // completion_tokens includes both, with reasoning_tokens a subset.
    let output = usage["candidatesTokenCount"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(thoughts);
    let cached = usage["cachedContentTokenCount"]
        .as_u64()
        .unwrap_or(0)
        .min(input);
    let mut details = json!({"cached_tokens": cached});
    if writes_uncounted {
        let written = if input >= GEMINI_4_MIN_CACHED_PROMPT {
            input - cached
        } else {
            0
        };
        details["cache_creation_input_tokens"] = json!(written);
    }
    Usage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: usage["totalTokenCount"]
            .as_u64()
            .unwrap_or(input.saturating_add(output)),
        prompt_tokens_details: Some(details),
        completion_tokens_details: Some(json!({"reasoning_tokens": thoughts})),
    }
}

#[cfg(test)]
fn gemini_request(request: &ChatCompletionRequest) -> Result<Value, RouterError> {
    gemini_request_with_levels(request, None)
}

/// The Gemini request for `request`; `known_levels` are the reasoning levels
/// the provider's catalog listed for the model, when it was read.
fn gemini_request_with_levels(
    request: &ChatCompletionRequest,
    known_levels: Option<&[String]>,
) -> Result<Value, RouterError> {
    reject_unsupported_parameters(request)?;
    let call_names = request
        .messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .filter_map(|call| {
            call.function
                .as_ref()
                .map(|function| (call.id.as_str(), function.name.as_str()))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let mut system_parts = Vec::new();
    let mut contents = Vec::new();
    let mut previous_was_tool = false;
    for message in &request.messages {
        if matches!(message.role.as_str(), "system" | "developer") {
            system_parts.extend(gemini_parts(message)?);
            continue;
        }
        if message.role == "function" {
            return Err(RouterError::invalid(
                "legacy function messages cannot be translated losslessly to Gemini",
                "messages.role",
            ));
        }
        let role = if message.role == "assistant" {
            "model"
        } else {
            "user"
        };
        let mut parts = gemini_parts(message)?;
        if message.role == "assistant" {
            restore_signed_parts(message, &mut parts);
            for (index, call) in message.tool_calls.iter().enumerate() {
                let function = call.function.as_ref().ok_or_else(|| {
                    RouterError::invalid(
                        "function tool call is missing function",
                        "messages.tool_calls",
                    )
                })?;
                let arguments: Value =
                    serde_json::from_str(&function.arguments).map_err(|error| {
                        RouterError::invalid(
                            format!("tool arguments are not valid JSON: {error}"),
                            "messages.tool_calls.function.arguments",
                        )
                    })?;
                let mut part = json!({"functionCall": {"id": call.id, "name": function.name, "args": arguments}});
                if let Some(signature) = reasoning_signature(message, index) {
                    part["thoughtSignature"] = Value::String(signature.into());
                }
                parts.push(part);
            }
        }
        if message.role == "tool" {
            let name = message
                .name
                .as_deref()
                .or_else(|| {
                    message
                        .tool_call_id
                        .as_deref()
                        .and_then(|id| call_names.get(id).copied())
                })
                .ok_or_else(|| {
                    RouterError::invalid(
                        "Gemini tool result cannot be matched to a prior tool call",
                        "messages.tool_call_id",
                    )
                })?;
            let output = message_text(message);
            parts = vec![json!({"functionResponse": {
                "id": message.tool_call_id, "name": name, "response": {"output": output}
            }})];
        }
        if message.role == "tool" && previous_was_tool {
            if let Some(previous) = contents
                .last_mut()
                .and_then(|value: &mut Value| value["parts"].as_array_mut())
            {
                previous.extend(parts);
            }
        } else {
            contents.push(json!({"role": role, "parts": parts}));
        }
        previous_was_tool = message.role == "tool";
    }
    sign_unsigned_calls(&mut contents, &request.model);
    let declarations = request.tools.iter().map(|tool| {
        let function = tool.function.as_ref().ok_or_else(|| RouterError::invalid("Gemini supports function tools only", "tools"))?;
        Ok(json!({"name": function.name, "description": function.description, "parametersJsonSchema": function.parameters}))
    }).collect::<Result<Vec<Value>, RouterError>>()?;
    let mut body = json!({"contents": contents});
    if !system_parts.is_empty() {
        body["systemInstruction"] = json!({"parts": system_parts});
    }
    if !declarations.is_empty() {
        body["tools"] = json!([{"functionDeclarations": declarations}]);
    }
    if let Some(choice) = &request.tool_choice {
        let config = gemini_tool_choice(choice)?;
        if config["mode"] == "ANY"
            && let Some(declarations) = body.pointer_mut("/tools/0/functionDeclarations")
        {
            // Forced calling compiles each schema into a decoding grammar, and
            // Gemini answers 400 "invalid argument" to an array bound over
            // complex items (e.g. 100 `anyOf` objects); clients validate calls.
            strip_max_items(declarations);
        }
        body["toolConfig"] = json!({"functionCallingConfig": config});
    }
    let mut generation = json!({});
    if let Some(value) = request.max_completion_tokens.or(request.max_tokens) {
        generation["maxOutputTokens"] = value.into();
    }
    copy_number(&mut generation, "temperature", request.temperature);
    copy_number(&mut generation, "topP", request.top_p);
    copy_number(
        &mut generation,
        "frequencyPenalty",
        request.frequency_penalty,
    );
    copy_number(&mut generation, "presencePenalty", request.presence_penalty);
    if let Some(seed) = request.seed {
        // Google takes 32 bits. A longer seed keeps its lowest ones, so the
        // same seed still asks for the same answer.
        #[allow(clippy::cast_possible_truncation)]
        let seed = seed as i32;
        generation["seed"] = seed.into();
    }
    if let Some(stop) = &request.stop {
        generation["stopSequences"] = match stop {
            Value::String(value) => json!([value]),
            value => value.clone(),
        };
    }
    if let Some(format) = &request.response_format {
        if let Some(schema) = format
            .get("json_schema")
            .and_then(|value| value.get("schema"))
        {
            generation["responseMimeType"] = json!("application/json");
            generation["responseJsonSchema"] = schema.clone();
        } else if format.get("type").and_then(Value::as_str) == Some("json_object") {
            generation["responseMimeType"] = json!("application/json");
        }
    }
    if request.reasoning.is_some() || request.reasoning_effort.is_some() {
        let reasoning = request.reasoning.as_ref();
        let mut thinking =
            json!({"includeThoughts": reasoning.and_then(|value| value.exclude) != Some(true)});
        let effort = reasoning
            .and_then(|value| value.effort.as_deref())
            .or(request.reasoning_effort.as_deref());
        let disabled = reasoning.and_then(|value| value.enabled) == Some(false);
        if disabled && effort.is_some_and(|value| value != "none") {
            return Err(RouterError::invalid(
                "reasoning.enabled=false conflicts with reasoning effort",
                "reasoning",
            ));
        }
        let effort = if disabled { Some("none") } else { effort };
        let budget = reasoning.and_then(|value| value.max_tokens);
        if budget.is_some() && effort.is_some() {
            return Err(RouterError::invalid(
                "choose a reasoning effort or token budget, not both",
                "reasoning",
            ));
        }
        if let Some(tokens) = budget {
            thinking["thinkingBudget"] = tokens.into();
        } else if let Some(effort) = effort {
            // The catalog's levels for this model, else the table's. A level
            // the model lacks becomes its nearest one; a model neither knows
            // gets the level as asked and the provider decides.
            let levels: Vec<&str> = match known_levels {
                Some(levels) if !levels.is_empty() => levels.iter().map(String::as_str).collect(),
                _ => crate::models::gemini_reasoning_efforts(&request.model),
            };
            let effort = crate::models::nearest_effort(effort, &levels);
            if request.model.starts_with("gemini-2.5") {
                let budget =
                    match crate::models::nearest_effort(effort, &["none", "low", "medium", "high"])
                    {
                        "none" => 0,
                        "low" => 2_048,
                        "medium" => 8_192,
                        _ => 24_576,
                    };
                let limit = request.max_completion_tokens.or(request.max_tokens);
                thinking["thinkingBudget"] =
                    json!(within_output_limit(&request.model, budget, limit));
            } else {
                thinking["thinkingLevel"] = Value::String(effort.to_owned());
            }
        }
        generation["thinkingConfig"] = thinking;
    }
    if generation
        .as_object()
        .is_some_and(|object| !object.is_empty())
    {
        body["generationConfig"] = generation;
    }
    Ok(body)
}

/// A Gemini 2.5 thinking budget that leaves the answer room: thinking counts
/// against the response's output limit, so with a limit set it gets at most
/// half of it. Thinking that was asked for stays on unless half the limit is
/// less than the model thinks at all: 2.5 Pro, which cannot turn thinking
/// off, then thinks its minimum of 128 tokens, and a model that can turn it
/// off (Flash-Lite thinks at least 512 tokens when it thinks) does.
fn within_output_limit(model: &str, budget: u64, limit: Option<u64>) -> u64 {
    let pro = model.starts_with("gemini-2.5-pro");
    let least = if pro {
        128
    } else if model.contains("flash-lite") {
        512
    } else {
        1
    };
    match limit.filter(|limit| *limit > 0) {
        Some(limit) if budget > 0 => match budget.min(limit / 2) {
            half if half >= least => half,
            _ if pro => least,
            _ => 0,
        },
        _ => budget,
    }
}

fn gemini_parts(message: &Message) -> Result<Vec<Value>, RouterError> {
    match &message.content {
        Some(MessageContent::Text(text)) => Ok(vec![json!({"text": text})]),
        Some(MessageContent::Parts(parts)) => parts.iter().map(|part| match part.kind.as_str() {
            "text" => Ok(json!({"text": part.text.as_deref().unwrap_or_default()})),
            "image_url" => media_part(&part.image_url.as_ref().ok_or_else(|| RouterError::invalid("image_url part is missing image_url", "messages.content.image_url"))?.url),
            "file" => media_part(part.file.as_ref().and_then(|file| file.file_data.as_deref()).ok_or_else(|| RouterError::invalid("file part is missing file_data", "messages.content.file.file_data"))?),
            "video_url" => media_part(&part.video_url.as_ref().ok_or_else(|| RouterError::invalid("video_url part is missing video_url", "messages.content.video_url"))?.url),
            "input_audio" => {
                let audio = part.input_audio.as_ref().ok_or_else(|| RouterError::invalid("input_audio part is missing input_audio", "messages.content.input_audio"))?;
                Ok(json!({"inlineData": {"mimeType": audio_mime(&audio.format)?, "data": audio.data}}))
            }
            other => Err(RouterError::invalid(format!("Gemini cannot accept {other}"), "messages.content.type")),
        }).collect(),
        None => Ok(Vec::new()),
    }
}

fn media_part(value: &str) -> Result<Value, RouterError> {
    if value.starts_with("https://") {
        return Ok(json!({"fileData": {"fileUri": value}}));
    }
    let payload = value.strip_prefix("data:").ok_or_else(|| {
        RouterError::invalid("attachment must be HTTPS or a data URL", "messages.content")
    })?;
    let (metadata, data) = payload
        .split_once(',')
        .ok_or_else(|| RouterError::invalid("malformed data URL", "messages.content"))?;
    let mime = metadata.strip_suffix(";base64").ok_or_else(|| {
        RouterError::invalid("data URL must use base64 encoding", "messages.content")
    })?;
    Ok(json!({"inlineData": {"mimeType": mime, "data": data}}))
}

fn audio_mime(format: &str) -> Result<&'static str, RouterError> {
    match format {
        "wav" => Ok("audio/wav"),
        "mp3" => Ok("audio/mpeg"),
        "flac" => Ok("audio/flac"),
        "aac" => Ok("audio/aac"),
        "ogg" => Ok("audio/ogg"),
        _ => Err(RouterError::invalid(
            "unsupported input_audio format",
            "messages.content.input_audio.format",
        )),
    }
}

/// What Google asks a replayed function call to carry in place of a thought
/// signature the caller does not have.
const SKIP_SIGNATURE_CHECK: &str = "skip_thought_signature_validator";

/// Gives the first function call of each model content that has no thought
/// signature the one Google takes in place of a missing signature. Gemini 3
/// and later sign the first call of every step and refuse a request whose
/// current turn holds an unsigned one ("Function call is missing a
/// `thought_signature`"). Clients that keep only the `OpenAI` fields of a
/// message lose signatures, and calls made by another model never had one.
/// Signatures the caller sent are kept as they are.
fn sign_unsigned_calls(contents: &mut [Value], model: &str) {
    let name = model.rsplit('/').next().unwrap_or(model);
    // A name without a version (`gemini-flash-latest`) follows the current models.
    if !name.starts_with("gemini-")
        || crate::models::gemini_generation(name).is_some_and(|generation| generation < 3)
    {
        return;
    }
    for content in contents
        .iter_mut()
        .filter(|content| content["role"] == "model")
    {
        let Some(parts) = content["parts"].as_array_mut() else {
            continue;
        };
        if let Some(first) = parts
            .iter_mut()
            .find(|part| part.get("functionCall").is_some())
            && first.get("thoughtSignature").is_none()
        {
            first["thoughtSignature"] = json!(SKIP_SIGNATURE_CHECK);
        }
    }
}

// Match call signatures by the stable call ID, with ordinal support for older
// clients. A signed text/thought part must never be applied to a function call.
fn reasoning_signature(message: &Message, index: usize) -> Option<&str> {
    message.reasoning_details.iter().find_map(|detail| {
        if detail.get("part").is_some()
            || detail.get("format").and_then(Value::as_str) != Some("google-gemini-v1")
        {
            return None;
        }
        let matches = detail.get("id").and_then(Value::as_str).map_or_else(
            || detail.get("index").and_then(Value::as_u64) == Some(index as u64),
            |id| {
                message
                    .tool_calls
                    .get(index)
                    .is_some_and(|call| call.id == id)
            },
        );
        matches
            .then(|| {
                detail
                    .get("data")
                    .or_else(|| detail.get("signature"))
                    .and_then(Value::as_str)
            })
            .flatten()
    })
}

fn restore_signed_parts(message: &Message, parts: &mut Vec<Value>) {
    let mut thoughts = Vec::new();
    for detail in &message.reasoning_details {
        if detail.get("format").and_then(Value::as_str) != Some("google-gemini-v1") {
            continue;
        }
        let Some(part) = detail
            .get("part")
            .filter(|part| part.get("thoughtSignature").is_some())
        else {
            continue;
        };
        if part.get("thought") == Some(&Value::Bool(true)) {
            thoughts.push(part.clone());
        } else if let Some(text) = part.get("text").and_then(Value::as_str) {
            // A streamed final signed text part is often only the final suffix
            // (or empty). Keep its original bytes and split it out of the
            // aggregated assistant text instead of duplicating it.
            let location = parts.iter().position(|current| {
                current
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|value| value.ends_with(text))
            });
            if let Some(location) = location {
                let current = parts[location]["text"].as_str().unwrap_or_default();
                let prefix = &current[..current.len() - text.len()];
                if prefix.is_empty() {
                    parts[location] = part.clone();
                } else {
                    parts[location]["text"] = json!(prefix);
                    parts.insert(location + 1, part.clone());
                }
            } else {
                parts.push(part.clone());
            }
        }
    }
    parts.splice(0..0, thoughts);
}

fn message_text(message: &Message) -> String {
    match &message.content {
        Some(MessageContent::Text(text)) => text.clone(),
        Some(MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|part| part.text.as_deref())
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
}

fn strip_max_items(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.remove("maxItems");
            object.values_mut().for_each(strip_max_items);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_max_items),
        _ => {}
    }
}

fn gemini_tool_choice(choice: &Value) -> Result<Value, RouterError> {
    if let Some(value) = choice.as_str() {
        return Ok(match value {
            "none" => json!({"mode": "NONE"}),
            "auto" => json!({"mode": "AUTO"}),
            "required" => json!({"mode": "ANY"}),
            _ => {
                return Err(RouterError::invalid(
                    "unsupported tool_choice",
                    "tool_choice",
                ));
            }
        });
    }
    if let Some(name) = choice.pointer("/function/name").and_then(Value::as_str) {
        return Ok(json!({"mode": "ANY", "allowedFunctionNames": [name]}));
    }
    Err(RouterError::invalid(
        "unsupported tool_choice",
        "tool_choice",
    ))
}

fn reject_unsupported_parameters(request: &ChatCompletionRequest) -> Result<(), RouterError> {
    for message in &request.messages {
        if !message.extra.is_empty()
            || matches!(&message.content, Some(MessageContent::Parts(parts)) if parts.iter().any(|part| !part.extra.is_empty()))
        {
            return Err(RouterError::invalid(
                "unsupported Gemini message fields",
                "messages",
            ));
        }
    }
    let unsupported = [
        (request.logit_bias.is_some(), "logit_bias"),
        (request.prediction.is_some(), "prediction"),
        (request.modalities.is_some(), "modalities"),
        (request.audio.is_some(), "audio"),
        (request.service_tier.is_some(), "service_tier"),
        (request.metadata.is_some(), "metadata"),
        (request.user.is_some(), "user"),
        (
            request.parallel_tool_calls == Some(false) && !request.tools.is_empty(),
            "parallel_tool_calls",
        ),
        (
            request
                .stream_options
                .as_ref()
                .and_then(|value| value.include_obfuscation)
                .is_some(),
            "stream_options.include_obfuscation",
        ),
    ];
    if let Some((_, parameter)) = unsupported.into_iter().find(|(present, _)| *present) {
        return Err(RouterError::invalid(
            format!("Gemini adapter cannot preserve {parameter}"),
            parameter,
        ));
    }
    if request.tools.iter().any(|tool| {
        !tool.extra.is_empty()
            || tool.function.as_ref().and_then(|function| function.strict) == Some(true)
    }) {
        return Err(RouterError::invalid(
            "Gemini adapter cannot preserve strict or extended tool fields",
            "tools",
        ));
    }
    if request
        .reasoning
        .as_ref()
        .is_some_and(|value| !value.extra.is_empty())
        || request
            .stream_options
            .as_ref()
            .is_some_and(|value| !value.extra.is_empty())
    {
        return Err(RouterError::invalid(
            "unsupported Gemini extension fields",
            "body",
        ));
    }
    Ok(())
}

fn copy_number(body: &mut Value, key: &str, value: Option<f64>) {
    if let Some(number) = value.and_then(serde_json::Number::from_f64) {
        body[key] = Value::Number(number);
    }
}

fn normalize_finish(reason: &str) -> &str {
    match reason {
        "STOP" => "stop",
        "MAX_TOKENS" => "length",
        "SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" => "content_filter",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use router_protocol::ChatCompletionRequest;
    use serde_json::{Value, json};

    use super::{gemini_request, gemini_request_with_levels};

    /// Gemini 4's cache writes cost more than input from 2027-01-12 and go
    /// uncounted: every prompt token not read from the cache is reported as
    /// written, so a request is never billed below Google's charge. Older
    /// Gemini models report none.
    #[test]
    fn gemini_4_prompt_tokens_not_read_from_the_cache_are_reported_as_written() {
        for model in [
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-helium",
            "gemini-4-helium",
            "google/gemini-helium",
        ] {
            assert!(super::writes_cache_uncounted(model), "{model}");
        }
        for model in [
            "gemini-3.8-flash",
            "gemini-3.1-pro-preview",
            "gemini-2.5-pro",
            "gemini-flash-latest",
        ] {
            assert!(!super::writes_cache_uncounted(model), "{model}");
        }
        let report = json!({"promptTokenCount": 100_000, "candidatesTokenCount": 2_000, "cachedContentTokenCount": 60_000});
        let usage = super::gemini_usage(&report, true);
        let details = usage.prompt_tokens_details.unwrap();
        assert_eq!(details["cached_tokens"], 60_000);
        assert_eq!(details["cache_creation_input_tokens"], 40_000);
        assert_eq!(usage.prompt_tokens, 100_000);
        let older = super::gemini_usage(&report, false);
        assert!(older.prompt_tokens_details.unwrap()["cache_creation_input_tokens"].is_null());
        // A prompt shorter than Google caches writes nothing.
        let written = |prompt: u64| {
            super::gemini_usage(
                &json!({"promptTokenCount": prompt, "candidatesTokenCount": 1}),
                true,
            )
            .prompt_tokens_details
            .unwrap()["cache_creation_input_tokens"]
                .clone()
        };
        assert_eq!(written(4_095), 0);
        assert_eq!(written(4_096), 4_096);
    }

    #[test]
    fn usage_includes_reasoning_output_and_cached_input() {
        let usage = super::gemini_usage(
            &json!({"promptTokenCount": 100, "candidatesTokenCount": 5, "thoughtsTokenCount": 40, "cachedContentTokenCount": 60}),
            false,
        );
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens
            ),
            (100, 45, 145)
        );
        assert_eq!(usage.prompt_tokens_details.unwrap()["cached_tokens"], 60);
        assert_eq!(
            usage.completion_tokens_details.unwrap()["reasoning_tokens"],
            40
        );
        let plain = super::gemini_usage(
            &json!({"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}),
            false,
        );
        assert_eq!(plain.completion_tokens, 2);
        assert_eq!(plain.total_tokens, 5);
    }

    #[test]
    fn a_thinking_budget_leaves_at_least_half_the_output_limit_for_the_answer() {
        let budget = |model: &str, effort: &str, limit: Value| {
            let mut request = json!({"model":model,"messages":[{"role":"user","content":"hi"}],"reasoning_effort":effort});
            if !limit.is_null() {
                request["max_tokens"] = limit;
            }
            let body = gemini_request(&serde_json::from_value(request).unwrap()).unwrap();
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"].clone()
        };
        // Without a limit, as before.
        assert_eq!(budget("gemini-2.5-pro", "low", Value::Null), 2_048);
        assert_eq!(budget("gemini-2.5-flash", "high", Value::Null), 24_576);
        // Half of the limit at most: a short verdict within 2048 tokens keeps
        // room after thinking, and thinking that was asked for stays on.
        assert_eq!(budget("gemini-2.5-pro", "low", json!(2_048)), 1_024);
        assert_eq!(budget("gemini-2.5-flash", "low", json!(2_048)), 1_024);
        assert_eq!(budget("gemini-2.5-flash-lite", "low", json!(2_048)), 1_024);
        assert_eq!(budget("gemini-2.5-flash", "high", json!(8_192)), 4_096);
        assert_eq!(budget("gemini-2.5-flash", "low", json!(32_000)), 2_048);
        // `max_completion_tokens` wins over `max_tokens`, as for the limit.
        let body = gemini_request(
            &serde_json::from_value(json!({"model":"gemini-2.5-pro","messages":[],"reasoning_effort":"low","max_tokens":32_000,"max_completion_tokens":1_000})).unwrap(),
        )
        .unwrap();
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 1_000);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            500
        );
        // Below a model's least: 2.5 Pro thinks its 128, and a model that can
        // stop thinking stops rather than take more than half the limit.
        assert_eq!(budget("gemini-2.5-pro", "low", json!(100)), 128);
        assert_eq!(budget("gemini-2.5-flash-lite", "low", json!(600)), 0);
        assert_eq!(budget("gemini-2.5-flash", "low", json!(1)), 0);
        // Thinking asked off stays off.
        assert_eq!(budget("gemini-2.5-flash", "none", json!(2_048)), 0);
        // A budget the client chose itself is sent as chosen.
        let body = gemini_request(
            &serde_json::from_value(json!({"model":"gemini-2.5-flash","messages":[],"reasoning":{"max_tokens":3_000},"max_tokens":2_048})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            3_000
        );
    }

    #[test]
    fn every_advertised_gemini_effort_uses_its_generation_contract() {
        for model in [
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
            "gemini-3-pro-preview",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
        ] {
            for effort in crate::models::gemini_reasoning_efforts(model) {
                let request = serde_json::from_value(json!({"model":model,"messages":[{"role":"user","content":"hi"}],"reasoning_effort":effort})).unwrap();
                let body = gemini_request(&request).unwrap();
                let thinking = &body["generationConfig"]["thinkingConfig"];
                if model.starts_with("gemini-2.5") {
                    assert!(thinking["thinkingLevel"].is_null());
                    assert!(thinking["thinkingBudget"].is_number());
                } else {
                    assert_eq!(thinking["thinkingLevel"], effort);
                    assert!(thinking["thinkingBudget"].is_null());
                }
                assert_eq!(thinking["includeThoughts"], true);
            }
        }
        // A level the model lacks becomes its nearest one instead of a 400
        // from the router: Gemini 4 and 3.8 Flash have no `minimal` or `none`.
        let level = |model: &str, effort: &str, known: Option<&[String]>| {
            let request = serde_json::from_value(
                json!({"model":model,"messages":[],"reasoning_effort":effort}),
            )
            .unwrap();
            let body = gemini_request_with_levels(&request, known).unwrap();
            body["generationConfig"]["thinkingConfig"].clone()
        };
        for (model, effort, expected) in [
            ("gemini-4-argon", "minimal", "low"),
            ("gemini-4-argon", "none", "low"),
            ("gemini-4-argon", "max", "high"),
            ("gemini-4-argon", "xhigh", "high"),
            // Neon and Hydrogen think at `xhigh`, and `max` goes as `xhigh`;
            // Carbon, like Argon, stops at `high`.
            ("gemini-4-neon", "xhigh", "xhigh"),
            ("gemini-4-neon", "max", "xhigh"),
            ("gemini-4-neon", "none", "low"),
            ("gemini-4-neon", "minimal", "low"),
            ("gemini-4-hydrogen", "max", "xhigh"),
            ("gemini-4-hydrogen", "minimal", "low"),
            ("gemini-4-carbon", "xhigh", "high"),
            ("gemini-4-carbon", "max", "high"),
            ("gemini-4-carbon", "none", "low"),
            // Helium thinks at every level from `minimal` to `xhigh`.
            ("gemini-helium", "none", "minimal"),
            ("gemini-helium", "max", "xhigh"),
            ("gemini-4-helium", "minimal", "minimal"),
            ("gemini-3.8-flash", "minimal", "low"),
            ("gemini-3-pro-preview", "medium", "high"),
            // A generation the table has never seen gets the newest levels.
            ("gemini-5-flash", "xhigh", "high"),
        ] {
            assert_eq!(
                level(model, effort, None)["thinkingLevel"],
                expected,
                "{model} {effort}"
            );
        }
        assert_eq!(
            level("gemini-2.5-pro", "none", None)["thinkingBudget"],
            2_048
        );
        // The catalog's levels win over the table's.
        let listed = ["minimal".to_owned(), "low".to_owned(), "ultra".to_owned()];
        assert_eq!(
            level("gemini-4-argon", "minimal", Some(&listed))["thinkingLevel"],
            "minimal"
        );
        assert_eq!(
            level("gemini-4-argon", "max", Some(&listed))["thinkingLevel"],
            "ultra"
        );
        // A model neither knows gets the level as asked; the provider decides.
        assert_eq!(level("learnlm-9", "ultra", None)["thinkingLevel"], "ultra");
    }

    #[test]
    fn preserves_json_schemas_for_haarness_tools_and_structured_output() {
        let schema = serde_json::json!({
            "type": "object", "additionalProperties": false,
            "properties": {
                "agent": {"type": ["string", "null"]},
                "additionalProperties": {"type": "boolean"},
                "schedule": {"oneOf": [
                    {"type":"object", "properties":{"kind":{"const":"cron"}}},
                    {"type":"object", "properties":{"kind":{"const":"interval"}}}
                ]}
            }
        });
        let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model":"gemini/test", "messages":[{"role":"user","content":"hi"}],
            "tools":[{"type":"function","function":{"name":"schedule","parameters":schema}}],
            "response_format":{"type":"json_schema","json_schema":{"name":"result","schema":schema}}
        }))
        .unwrap();
        let body = gemini_request(&request).unwrap();
        let declaration = &body["tools"][0]["functionDeclarations"][0];
        assert_eq!(declaration["parametersJsonSchema"], schema);
        assert!(declaration.get("parameters").is_none());
        assert_eq!(body["generationConfig"]["responseJsonSchema"], schema);
    }

    #[test]
    fn forced_tool_calls_leave_out_array_bounds_gemini_cannot_compile() {
        let schema = serde_json::json!({"type":"object","properties":{"fields":{
            "type":"array","maxItems":100,"minItems":1,"items":{"anyOf":[{"type":"object"}]}
        }}});
        for (choice, stripped) in [
            (serde_json::json!("required"), true),
            (
                serde_json::json!({"type":"function","function":{"name":"fill"}}),
                true,
            ),
            (serde_json::json!("auto"), false),
        ] {
            let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
                "model":"gemini/test", "messages":[{"role":"user","content":"hi"}],
                "tools":[{"type":"function","function":{"name":"fill","parameters":schema}}],
                "tool_choice": choice
            }))
            .unwrap();
            let body = gemini_request(&request).unwrap();
            let fields = &body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["properties"]
                ["fields"];
            assert_eq!(fields.get("maxItems").is_none(), stripped, "{choice}");
            assert_eq!(fields["minItems"], 1);
        }
    }

    #[test]
    fn preserves_gemini_thought_signature_on_tool_history() {
        let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model":"gemini/test",
            "messages":[{"role":"assistant","reasoning_details":[{
                "type":"reasoning.encrypted","format":"google-gemini-v1","index":0,"data":"opaque"
            }],"tool_calls":[{"id":"call","type":"function","function":{"name":"weather","arguments":"{}"}}]}]
        })).unwrap();
        let body = gemini_request(&request).unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0]["thoughtSignature"],
            "opaque"
        );
    }

    /// A client that keeps only the `OpenAI` fields drops the signatures; the
    /// request Gemini refused read "Function call is missing a
    /// `thought_signature` in functionCall parts ... position 10".
    #[test]
    fn a_call_that_comes_without_its_signature_carries_googles_stand_in() {
        let request = |model: &str, details: serde_json::Value| -> ChatCompletionRequest {
            serde_json::from_value(serde_json::json!({
                "model": model,
                "messages": [
                    {"role":"user","content":"Read both"},
                    {"role":"assistant","reasoning_details":details,"tool_calls":[
                        {"id":"a","type":"function","function":{"name":"read","arguments":"{}"}},
                        {"id":"b","type":"function","function":{"name":"read","arguments":"{}"}}
                    ]},
                    {"role":"tool","tool_call_id":"a","content":"one"},
                    {"role":"tool","tool_call_id":"b","content":"two"},
                    {"role":"assistant","content":"And now this","tool_calls":[
                        {"id":"c","type":"function","function":{"name":"read","arguments":"{}"}}
                    ]},
                    {"role":"tool","tool_call_id":"c","content":"three"}
                ]
            }))
            .unwrap()
        };
        let signature = |body: &serde_json::Value, content: usize, part: usize| {
            body["contents"][content]["parts"][part]
                .get("thoughtSignature")
                .and_then(|value| value.as_str().map(str::to_owned))
        };
        for model in ["gemini-4-carbon", "gemini-3.5-flash", "gemini-flash-latest"] {
            let body = gemini_request(&request(model, serde_json::json!([]))).unwrap();
            let stand_in = Some(super::SKIP_SIGNATURE_CHECK.to_owned());
            // The first call of each step; Gemini never signs the others.
            assert_eq!(signature(&body, 1, 0), stand_in, "{model}");
            assert_eq!(signature(&body, 1, 1), None, "{model}");
            assert_eq!(signature(&body, 3, 0), None, "text, not a call: {model}");
            assert_eq!(signature(&body, 3, 1), stand_in, "{model}");
        }
        // The model's own signature is replayed untouched.
        let signed = serde_json::json!([{
            "type":"reasoning.encrypted","format":"google-gemini-v1","id":"a","index":0,"data":"opaque"
        }]);
        let body = gemini_request(&request("gemini-4-carbon", signed)).unwrap();
        assert_eq!(signature(&body, 1, 0).as_deref(), Some("opaque"));
        // Gemini 2.5 checks no signatures.
        let body = gemini_request(&request("gemini-2.5-flash", serde_json::json!([]))).unwrap();
        assert_eq!(signature(&body, 1, 0), None);
    }

    #[test]
    fn a_seed_reaches_gemini_in_the_bits_it_takes() {
        let seed = |seed: Option<i64>| {
            let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
                "model":"gemini-4-carbon","seed":seed,"messages":[{"role":"user","content":"hi"}]
            }))
            .unwrap();
            gemini_request(&request).unwrap()["generationConfig"]
                .get("seed")
                .cloned()
        };
        assert_eq!(seed(Some(42)), Some(serde_json::json!(42)));
        assert_eq!(seed(Some(-7)), Some(serde_json::json!(-7)));
        assert_eq!(seed(None), None);
        let long = seed(Some(9_007_199_254_740_993)).unwrap();
        assert!(i32::try_from(long.as_i64().unwrap()).is_ok());
        assert_eq!(Some(long), seed(Some(9_007_199_254_740_993)));
    }

    #[test]
    fn signed_text_and_thought_parts_are_replayed_without_duplicate_text_or_call_signatures() {
        let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model":"gemini/test", "messages":[{"role":"assistant","content":"Answer: 42",
                "reasoning_details":[
                    {"format":"google-gemini-v1","part":{"thought":true,"text":"first","thoughtSignature":"thought-1"}},
                    {"format":"google-gemini-v1","part":{"thought":true,"text":"second","thoughtSignature":"thought-2"}},
                    {"format":"google-gemini-v1","part":{"text":"42","thoughtSignature":"text-signature"}}
                ],
                "tool_calls":[{"id":"call-1","type":"function","function":{"name":"read","arguments":"{}"}}]
            }]
        })).unwrap();
        let body = gemini_request(&request).unwrap();
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "first");
        assert_eq!(parts[1]["text"], "second");
        assert_eq!(parts[2]["text"], "Answer: ");
        assert_eq!(parts[3]["text"], "42");
        assert_eq!(parts[3]["thoughtSignature"], "text-signature");
        assert!(parts[4].get("thoughtSignature").is_none());
    }

    /// Vertex's 404 for a model its regional location lacks, as it read on
    /// 2026-11-19 (with another project number).
    fn regional_404(project: &str, location: &str, model: &str) -> Vec<u8> {
        json!({"error":{"code":404,"status":"NOT_FOUND","message":format!(
            "Publisher model `projects/{project}/locations/{location}/publishers/google/models/{model}` was not found or your project does not have access to it. Please ensure you are using a valid model version."
        )}})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn a_regional_vertex_miss_names_the_project_whose_global_location_to_try() {
        use super::{project_less_vertex, regional_miss, vertex_global_base};
        assert_eq!(
            regional_miss(&regional_404("1234567", "asia-southeast1", "gemini-4-neon")).as_deref(),
            Some("1234567")
        );
        // Already global, another 404, or a project that is not an id: nothing to try.
        assert!(regional_miss(&regional_404("1234567", "global", "gemini-4-neon")).is_none());
        assert!(regional_miss(&regional_404("12/../34", "us-central1", "gemini-4-neon")).is_none());
        assert!(regional_miss(&regional_404("", "us-central1", "gemini-4-neon")).is_none());
        assert!(
            regional_miss(br#"{"error":{"code":404,"message":"models/gemini-gone is not found for API version v1"}}"#)
                .is_none()
        );
        assert!(regional_miss(b"not json").is_none());

        assert!(project_less_vertex(
            "https://aiplatform.googleapis.com/v1/publishers/google"
        ));
        assert!(project_less_vertex(
            "https://aiplatform.googleapis.com/v1/publishers/google/"
        ));
        assert!(!project_less_vertex(
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/google"
        ));
        assert!(!project_less_vertex(
            "https://generativelanguage.googleapis.com/v1beta"
        ));
        assert_eq!(
            vertex_global_base(
                "https://aiplatform.googleapis.com/v1/publishers/google",
                "1234567"
            )
            .as_deref(),
            Some(
                "https://aiplatform.googleapis.com/v1/projects/1234567/locations/global/publishers/google"
            )
        );
        assert!(
            vertex_global_base("https://generativelanguage.googleapis.com/v1beta", "1").is_none()
        );
    }

    #[test]
    fn global_vertex_models_are_remembered_per_key_and_model() {
        let global = super::VertexGlobal::default();
        global.remember("key-one", "1234567", "gemini-4-neon");
        global.remember("key-one", "1234567", "gemini-4-hydrogen");
        assert_eq!(
            global.project("key-one", "gemini-4-neon").as_deref(),
            Some("1234567")
        );
        assert_eq!(
            global.project("key-one", "gemini-4-hydrogen").as_deref(),
            Some("1234567")
        );
        // A model served where the endpoint is, and another key, stay as they were.
        assert!(global.project("key-one", "gemini-4-argon").is_none());
        assert!(global.project("key-two", "gemini-4-neon").is_none());
        // A key now in another project starts over there.
        global.remember("key-one", "7654321", "gemini-4-carbon");
        assert!(global.project("key-one", "gemini-4-neon").is_none());
        assert_eq!(
            global.project("key-one", "gemini-4-carbon").as_deref(),
            Some("7654321")
        );
        // Many keys never grow it without bound.
        for index in 0..=super::VERTEX_GLOBAL_KEYS {
            global.remember(&format!("caller-{index}"), "1", "gemini-4-neon");
        }
        assert!(global.0.lock().unwrap().len() <= super::VERTEX_GLOBAL_KEYS);
    }
}
