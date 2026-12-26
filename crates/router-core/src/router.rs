use std::{
    collections::{BTreeMap, HashMap},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_stream::try_stream;
use async_trait::async_trait;
use dashmap::DashMap;
use futures::{Stream, StreamExt};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use router_protocol::{ChatCompletionRequest, ModelObject, Usage};

use crate::{
    AppConfig, CircuitBreaker, CircuitState, ProviderConfig, ProviderKind, Requirements,
    RouterError,
    config::split_target,
    observability::{DIRECT_ROUTE, RouteLabels, UpstreamFailure, UpstreamFailureCounters},
};

pub type EventStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, RouterError>> + Send>>;
pub type AdapterMap = HashMap<String, Arc<dyn ProviderAdapter>>;

#[derive(Clone, Debug)]
pub enum ProviderEvent {
    TextDelta {
        index: u32,
        text: String,
    },
    ReasoningDelta {
        index: u32,
        text: String,
    },
    ReasoningDetail {
        index: u32,
        detail: serde_json::Value,
    },
    /// Reasoning text that arrived with the details carrying it, as one upstream chunk (`OpenRouter` sends both).
    /// Kept together so clients see the text once.
    Reasoning {
        index: u32,
        text: String,
        details: Vec<serde_json::Value>,
    },
    ToolCallDelta {
        choice_index: u32,
        tool_index: u32,
        id: Option<String>,
        kind: String,
        name: Option<String>,
        arguments: Option<String>,
    },
    Usage(Usage),
    /// The prompt's size as the provider reports it when it starts the
    /// response (Anthropic `message_start`): input and cache counts, output
    /// so far. The final `Usage` supersedes it; it exists so a stream cut
    /// before that report is still billed from the provider's own counts.
    /// Never forwarded to clients.
    PromptUsage(Usage),
    Finish {
        index: u32,
        reason: String,
    },
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    /// None means discovery is unavailable; preserve the previous catalog.
    async fn discover_models(
        &self,
        _config: &ProviderConfig,
        _api_key: Option<&SecretString>,
    ) -> Option<Vec<ModelObject>> {
        None
    }

    async fn stream(
        &self,
        model: &str,
        request: ChatCompletionRequest,
        capabilities: crate::Capabilities,
        api_key: Option<&SecretString>,
        cancel: CancellationToken,
    ) -> Result<EventStream, RouterError>;

    /// `stream` plus what the provider's response headers said about the call.
    /// The router calls this; adapters that read response headers override it
    /// and implement `stream` on top of it.
    async fn open_stream(
        &self,
        model: &str,
        request: ChatCompletionRequest,
        capabilities: crate::Capabilities,
        api_key: Option<&SecretString>,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, RouterError> {
        Ok(ProviderStream {
            events: self
                .stream(model, request, capabilities, api_key, cancel)
                .await?,
            upstream_request_id: None,
        })
    }
}

pub struct ProviderStream {
    pub events: EventStream,
    /// The provider's own request ID, when its response headers carried one.
    pub upstream_request_id: Option<String>,
}

pub struct RoutedStream {
    pub requested_model: String,
    pub provider: String,
    pub model: String,
    /// Bounded observability label: a declared model ID or `_undeclared`.
    pub metric_model: String,
    /// Bounded observability label: the configured alias or `_direct`.
    pub alias: String,
    pub attempts: usize,
    pub exclude_reasoning: bool,
    /// The serving provider's own request ID, when it sent one.
    pub upstream_request_id: Option<String>,
    pub stream: EventStream,
}

impl RoutedStream {
    #[must_use]
    pub fn labels(&self) -> RouteLabels {
        RouteLabels {
            alias: self.alias.clone(),
            provider: self.provider.clone(),
            model: self.metric_model.clone(),
        }
    }
}

/// A request that could not be routed, with what is known about where it went.
#[derive(Debug)]
pub struct RouteFailure {
    pub error: RouterError,
    /// Labels of the last target considered; `None` when the request named
    /// no configured target.
    pub labels: Option<RouteLabels>,
    /// Upstream calls made before giving up.
    pub attempts: usize,
}

#[derive(Default)]
struct RouteProgress {
    labels: Option<RouteLabels>,
    attempts: usize,
}

#[derive(Clone)]
struct TargetRuntime {
    provider: String,
    model: String,
    kind: ProviderKind,
    config: ProviderConfig,
    server_key: Option<Arc<SecretString>>,
    adapter: Arc<dyn ProviderAdapter>,
    breaker: Arc<CircuitBreaker>,
}

pub struct Router {
    config: Arc<AppConfig>,
    adapters: AdapterMap,
    provider_keys: HashMap<String, Arc<SecretString>>,
    breakers: DashMap<String, Arc<CircuitBreaker>>,
    upstream_failures: Arc<UpstreamFailureCounters>,
    /// When each provider last refused the router's own key for want of
    /// credit; a later answer on that key removes it.
    out_of_credit: DashMap<String, std::time::Instant>,
    model_catalog: Mutex<HashMap<String, Vec<ModelObject>>>,
    model_refresh: tokio::sync::Mutex<Option<std::time::Instant>>,
}

impl Router {
    pub fn new(config: AppConfig, adapters: AdapterMap) -> Result<Self, RouterError> {
        let provider_keys = config
            .providers
            .iter()
            .filter_map(|(provider, definition)| {
                definition.api_key_env.as_ref().map(|environment| {
                    std::env::var(environment)
                        .map(|value| (provider.clone(), SecretString::from(value)))
                        .map_err(|_| {
                            RouterError::invalid(
                                format!(
                                    "required secret environment variable {environment} is not set"
                                ),
                                format!("providers.{provider}.api_key_env"),
                            )
                        })
                })
            })
            .collect::<Result<HashMap<_, _>, _>>()?;
        Self::with_provider_keys(config, adapters, provider_keys)
    }

    pub fn with_provider_keys(
        config: AppConfig,
        adapters: AdapterMap,
        provider_keys: HashMap<String, SecretString>,
    ) -> Result<Self, RouterError> {
        for provider in config.providers.keys() {
            if !adapters.contains_key(provider) {
                return Err(RouterError::invalid(
                    format!("no adapter was constructed for provider {provider}"),
                    format!("providers.{provider}"),
                ));
            }
        }
        let breakers = DashMap::new();
        for provider in config.providers.keys() {
            breakers.insert(
                format!("{provider}/*"),
                Arc::new(CircuitBreaker::new(3, Duration::from_secs(30))),
            );
        }
        for model in config.models.keys() {
            breakers.insert(
                model.clone(),
                Arc::new(CircuitBreaker::new(3, Duration::from_secs(30))),
            );
        }
        Ok(Self {
            model_catalog: Mutex::new(HashMap::new()),
            model_refresh: tokio::sync::Mutex::new(None),
            upstream_failures: Arc::new(UpstreamFailureCounters::new(&config)),
            out_of_credit: DashMap::new(),
            config: Arc::new(config),
            adapters,
            provider_keys: provider_keys
                .into_iter()
                .map(|(provider, key)| (provider, Arc::new(key)))
                .collect(),
            breakers,
        })
    }

    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    #[must_use]
    pub fn models(&self, created: u64) -> Vec<ModelObject> {
        let aliases = self.config.aliases.keys().map(|id| ModelObject {
            id: id.clone(),
            object: "model".into(),
            created,
            owned_by: "haarness-router".into(),
            metadata: BTreeMap::default(),
        });
        let catalogs = self.model_catalog.lock().expect("model catalog lock");
        let alias_targets = self
            .config
            .aliases
            .values()
            .flat_map(|alias| &alias.targets)
            .collect::<std::collections::HashSet<_>>();
        // A declared model its provider's latest catalog no longer lists has
        // most likely been retired; it stays routable, but is not offered.
        // An alias that targets it keeps it listed, and a provider that could
        // not be read or listed nothing proves nothing.
        let still_listed = |id: &&String| {
            let Ok((provider, _)) = split_target(id) else {
                return true;
            };
            match catalogs.get(provider) {
                Some(listed) if !listed.is_empty() => {
                    alias_targets.contains(id) || listed.iter().any(|model| &model.id == *id)
                }
                _ => true,
            }
        };
        let concrete = self
            .config
            .models
            .keys()
            .filter(still_listed)
            .map(|id| ModelObject {
                id: id.clone(),
                object: "model".into(),
                created,
                owned_by: id
                    .split_once('/')
                    .map_or("unknown", |(provider, _)| provider)
                    .into(),
                metadata: BTreeMap::default(),
            });
        let mut models = aliases
            .chain(concrete)
            .map(|model| (model.id.clone(), model))
            .collect::<std::collections::BTreeMap<_, _>>();
        for catalog in catalogs.values() {
            for model in catalog {
                models.insert(model.id.clone(), model.clone());
            }
        }
        models.into_values().collect()
    }

    /// `capabilities` narrowed (or, for kind defaults, completed) by what the
    /// provider's catalog says of `target`: a model it lists as text-only is
    /// not sent images, whatever the provider kind usually reads.
    fn with_discovered(
        &self,
        target: &str,
        mut capabilities: crate::Capabilities,
        declared: bool,
    ) -> crate::Capabilities {
        let Ok((provider, _)) = split_target(target) else {
            return capabilities;
        };
        let catalogs = self.model_catalog.lock().expect("model catalog lock");
        let Some(model) = catalogs
            .get(provider)
            .and_then(|listed| listed.iter().find(|model| model.id == target))
        else {
            return capabilities;
        };
        let said = |field: &str| {
            model
                .metadata
                .get(field)
                .and_then(serde_json::Value::as_bool)
        };
        // Settings the operator wrote for the provider are only narrowed.
        if let Some(images) = said("supports_vision")
            && (!images || !declared)
        {
            capabilities.images = images;
        }
        if let Some(tools) = said("supports_tools")
            && (!tools || !declared)
        {
            capabilities.function_tools = tools;
            if !tools {
                capabilities.custom_tools = false;
                capabilities.parallel_tools = false;
            }
        }
        // A model that does not think may still be sent `reasoning_effort:
        // none`, so a catalog only ever adds reasoning.
        if said("supports_reasoning") == Some(true) && !declared {
            capabilities.reasoning = true;
        }
        capabilities
    }

    /// An upstream refusal of `target` as unknown, with up to three models its
    /// provider lists now, so a client on a retired model learns what to use.
    /// Status, type and code stay as they were.
    fn with_listed_alternatives(&self, mut error: RouterError, target: &str) -> RouterError {
        let unknown = error.status == http::StatusCode::NOT_FOUND
            || (error.status.is_client_error()
                && ["model_not_found", "not_found"]
                    .iter()
                    .any(|code| error.body.message.contains(&format!("({code}"))));
        let Ok((provider, model)) = split_target(target) else {
            return error;
        };
        if !unknown {
            return error;
        }
        let catalogs = self.model_catalog.lock().expect("model catalog lock");
        let Some(listed) = catalogs.get(provider) else {
            return error;
        };
        let shared = |id: &str| {
            id.split_once('/')
                .map_or(id, |(_, rest)| rest)
                .chars()
                .zip(model.chars())
                .take_while(|(left, right)| left == right)
                .count()
        };
        let mut others = listed
            .iter()
            .filter(|candidate| candidate.id != target)
            .collect::<Vec<_>>();
        if others.is_empty() {
            return error;
        }
        // Closest names first, then the newest.
        others.sort_by(|left, right| {
            shared(&right.id)
                .cmp(&shared(&left.id))
                .then(right.created.cmp(&left.created))
                .then(left.id.cmp(&right.id))
        });
        let names = others
            .iter()
            .take(3)
            .map(|candidate| candidate.id.as_str())
            .collect::<Vec<_>>();
        let names = match names.as_slice() {
            [one] => (*one).to_owned(),
            [first @ .., last] => format!("{} or {last}", first.join(", ")),
            [] => return error,
        };
        let still = listed.iter().any(|candidate| candidate.id == target);
        let lead = if still {
            format!("{provider} would not serve {model}")
        } else {
            format!("{provider} no longer lists {model}")
        };
        error.body.message = format!("{}. {lead}; try {names}.", error.body.message);
        error
    }

    /// Refresh account-visible models without putting discovery on the chat path.
    /// One bounded refresh serves concurrent clients; failures retain last success.
    pub async fn refresh_models(&self) {
        let mut last_refresh = self.model_refresh.lock().await;
        if last_refresh.is_some_and(|time| time.elapsed() < Duration::from_secs(300)) {
            return;
        }
        let results = futures::future::join_all(self.config.providers.iter().map(
            |(name, config)| async move {
                let adapter = self.adapters.get(name)?;
                let key = self.provider_keys.get(name).map(AsRef::as_ref);
                let mut catalog = tokio::time::timeout(
                    Duration::from_secs(10),
                    adapter.discover_models(config, key),
                )
                .await
                .ok()??;
                for model in &mut catalog {
                    model.id = format!("{name}/{}", model.id);
                    name.clone_into(&mut model.owned_by);
                }
                Some((name.clone(), catalog))
            },
        ))
        .await;
        let mut catalogs = self.model_catalog.lock().expect("model catalog lock");
        for (name, models) in results.into_iter().flatten() {
            catalogs.insert(name, models);
        }
        *last_refresh = Some(std::time::Instant::now());
    }

    #[must_use]
    pub fn circuit_states(&self) -> Vec<(String, CircuitState)> {
        let mut states = self
            .breakers
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().state()))
            .collect::<Vec<_>>();
        states.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        states
    }

    /// Whether the router's own account with `provider` was out of credit when
    /// it was last asked, so a model of another provider is the one to
    /// suggest. Requests are still sent: the account may be topped up at any
    /// time, and the answer to one says so. What is known this way is
    /// forgotten after [`OUT_OF_CREDIT_FOR`], since nobody may ask a provider
    /// that is not suggested.
    #[must_use]
    pub fn out_of_credit(&self, provider: &str) -> bool {
        self.out_of_credit
            .get(provider)
            .is_some_and(|since| since.elapsed() < OUT_OF_CREDIT_FOR)
    }

    /// Upstream failures by route and class, for every configured route.
    #[must_use]
    pub fn upstream_failures(&self) -> Vec<(RouteLabels, UpstreamFailure, u64)> {
        self.upstream_failures.snapshot()
    }

    pub async fn route(
        &self,
        request: ChatCompletionRequest,
        upstream_override: Option<SecretString>,
        cancel: CancellationToken,
    ) -> Result<RoutedStream, RouterError> {
        self.route_with_context(request, upstream_override, cancel)
            .await
            .map_err(|failure| failure.error)
    }

    /// `route`, keeping the bounded labels and attempt count of a failure so
    /// callers can report it without the client's raw model string.
    pub async fn route_with_context(
        &self,
        request: ChatCompletionRequest,
        upstream_override: Option<SecretString>,
        cancel: CancellationToken,
    ) -> Result<RoutedStream, RouteFailure> {
        let mut progress = RouteProgress::default();
        let result = self
            .route_targets(request, upstream_override, cancel, &mut progress)
            .await;
        result.map_err(|error| RouteFailure {
            error,
            labels: progress.labels,
            attempts: progress.attempts,
        })
    }

    async fn route_targets(
        &self,
        request: ChatCompletionRequest,
        upstream_override: Option<SecretString>,
        cancel: CancellationToken,
        progress: &mut RouteProgress,
    ) -> Result<RoutedStream, RouterError> {
        let requirements = Requirements::from_request(&request)?;
        let exclude_reasoning = request
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.exclude)
            .unwrap_or(false);
        let requested_model = request.model.clone();
        let (alias, targets) = if let Some(alias) = self.config.aliases.get(&requested_model) {
            if upstream_override.is_some() {
                return Err(RouterError::invalid(
                    "X-Upstream-API-Key requires an exact provider/model and cannot be used with aliases",
                    "model",
                ));
            }
            (requested_model.clone(), alias.targets.clone())
        } else {
            (DIRECT_ROUTE.to_owned(), vec![requested_model.clone()])
        };

        let mut last_retryable = None;
        let mut capability_failures = Vec::new();
        for target in targets {
            let mut runtime = self.target_runtime(&target)?;
            let labels = RouteLabels::for_target(&self.config, &alias, &target)?;
            progress.labels = Some(labels.clone());
            if upstream_override.is_some() {
                // Customer-key quotas and failures must not trip or heal the shared
                // system-credential circuit. An override has one exact target;
                // a request-local breaker avoids unbounded per-secret state.
                runtime.breaker = Arc::new(CircuitBreaker::new(3, Duration::from_secs(30)));
            }
            if let Some(affinity) = requirements.affinity
                && runtime.kind.reasoning_affinity() != Some(affinity)
                && !runtime.config.serves_every_reasoning_format()
            {
                capability_failures.push(format!(
                    "{target} can't continue reasoning that only {affinity} can read"
                ));
                continue;
            }
            let capabilities = self
                .config
                .models
                .get(&target)
                .and_then(|model| model.capabilities)
                .unwrap_or_else(|| {
                    self.with_discovered(
                        &target,
                        runtime.config.effective_capabilities(),
                        runtime.config.capabilities.is_some(),
                    )
                });
            let missing = capabilities.missing(&requirements);
            if !missing.is_empty() {
                capability_failures.push(format!(
                    "{target} doesn't take {}",
                    missing
                        .iter()
                        .map(|feature| readable_feature(feature))
                        .collect::<Vec<_>>()
                        .join(" or ")
                ));
                continue;
            }
            if !request.extra.is_empty() && !runtime.config.allow_unknown_fields {
                capability_failures.push(format!(
                    "{target}: unsupported request fields {}",
                    request.extra.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
                continue;
            }
            let Some(circuit_permit) = runtime.breaker.allow() else {
                last_retryable = Some(resting(&runtime.breaker));
                continue;
            };
            progress.attempts += 1;
            let selected_key = upstream_override.as_ref().or(runtime.server_key.as_deref());
            if selected_key.is_none() {
                runtime.breaker.failure(circuit_permit);
                last_retryable = Some(RouterError::unavailable(format!(
                    "provider {} has no configured API key",
                    runtime.provider
                )));
                continue;
            }
            // The first-event budget includes waiting for HTTP response headers.
            // An adapter may not yield a stream until headers arrive; timing only
            // stream.next() lets a busy upstream hold a request indefinitely.
            let deadline = tokio::time::Instant::now()
                + Duration::from_millis(self.config.server.first_byte_timeout_ms);
            let result = tokio::select! {
                () = cancel.cancelled() => {
                    runtime.breaker.cancel(circuit_permit);
                    return Err(RouterError::new(
                        http::StatusCode::REQUEST_TIMEOUT, "request cancelled", "request_error", "request_cancelled",
                    ));
                },
                result = tokio::time::timeout_at(deadline, runtime.adapter.open_stream(
                    &runtime.model, request.clone(), capabilities, selected_key, cancel.child_token(),
                )) => result.unwrap_or_else(|_| Err(RouterError::timeout(format!(
                    "provider {} did not produce response headers before the deadline", runtime.provider,
                )).with_upstream_failure(UpstreamFailure::Timeout))),
            };
            let own_key = upstream_override.is_none();
            let result = result.map_err(|error| for_key(error, own_key));
            // Only failures the provider transport classified reached the
            // provider; translation and attachment errors are not counted.
            if let Err(error) = &result
                && let Some(failure) = error.upstream_failure
            {
                self.upstream_failures.record(&labels, failure);
            }
            let ProviderStream {
                events: mut stream,
                upstream_request_id,
            } = match result {
                Ok(stream) => stream,
                Err(error) if own_key && error.is_out_of_credit() => {
                    // Every request fails this way, and quickly, until the
                    // account is topped up: an open circuit would only hide why.
                    runtime.breaker.cancel(circuit_permit);
                    self.out_of_credit
                        .insert(runtime.provider.clone(), std::time::Instant::now());
                    last_retryable = Some(error);
                    continue;
                }
                Err(error)
                    if error.retryable && !error.ambiguous && upstream_override.is_none() =>
                {
                    runtime.breaker.failure(circuit_permit);
                    last_retryable = Some(error);
                    continue;
                }
                Err(error) => {
                    if error.retryable || error.status.is_server_error() {
                        runtime.breaker.failure(circuit_permit);
                    } else {
                        runtime.breaker.success(circuit_permit);
                    }
                    return Err(self.with_listed_alternatives(error, &target));
                }
            };
            let first = tokio::select! {
                () = cancel.cancelled() => {
                    runtime.breaker.cancel(circuit_permit);
                    return Err(RouterError::new(
                        http::StatusCode::REQUEST_TIMEOUT, "request cancelled", "request_error", "request_cancelled",
                    ));
                },
                first = tokio::time::timeout_at(deadline, stream.next()) => first,
            };
            let first = first
                .map(|first| first.map(|first| first.map_err(|error| for_key(error, own_key))));
            let failure = match &first {
                Ok(Some(Ok(_))) => None,
                Ok(Some(Err(error))) => Some(stream_failure(error)),
                Ok(None) => Some(UpstreamFailure::Other),
                Err(_) => Some(UpstreamFailure::Timeout),
            };
            if let Some(failure) = failure {
                self.upstream_failures.record(&labels, failure);
            }
            // The provider's ID arrived with the headers; keep it on failures.
            let with_request_id = |mut error: RouterError| {
                if error.upstream_request_id().is_none() {
                    error = error.with_upstream_request_id(upstream_request_id.clone());
                }
                error
            };
            let first = match first {
                Ok(Some(Ok(event))) => event,
                Ok(Some(Err(error))) if own_key && error.is_out_of_credit() => {
                    runtime.breaker.cancel(circuit_permit);
                    self.out_of_credit
                        .insert(runtime.provider.clone(), std::time::Instant::now());
                    last_retryable = Some(with_request_id(error));
                    continue;
                }
                Ok(Some(Err(error)))
                    if error.retryable && !error.ambiguous && upstream_override.is_none() =>
                {
                    runtime.breaker.failure(circuit_permit);
                    last_retryable = Some(with_request_id(error));
                    continue;
                }
                Ok(Some(Err(error))) => {
                    if error.retryable || error.status.is_server_error() {
                        runtime.breaker.failure(circuit_permit);
                    } else {
                        runtime.breaker.success(circuit_permit);
                    }
                    return Err(self.with_listed_alternatives(with_request_id(error), &target));
                }
                Ok(None) => {
                    runtime.breaker.failure(circuit_permit);
                    last_retryable = Some(with_request_id(RouterError::upstream(
                        http::StatusCode::BAD_GATEWAY,
                        format!("provider {} returned an empty stream", runtime.provider),
                    )));
                    continue;
                }
                Err(_) => {
                    runtime.breaker.failure(circuit_permit);
                    return Err(with_request_id(RouterError::timeout(format!(
                        "provider {} did not produce a first event before the deadline",
                        runtime.provider
                    ))));
                }
            };
            runtime.breaker.success(circuit_permit);
            if own_key {
                self.out_of_credit.remove(&runtime.provider);
            }
            let breaker = Arc::clone(&runtime.breaker);
            let failures = Arc::clone(&self.upstream_failures);
            let stream_labels = labels.clone();
            let wrapped = Box::pin(try_stream! {
                yield first;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(event) => yield event,
                        Err(error) => {
                            breaker.stream_failure();
                            failures.record(&stream_labels, stream_failure(&error));
                            Err(error)?;
                        }
                    }
                }
            });
            return Ok(RoutedStream {
                requested_model,
                provider: runtime.provider,
                model: runtime.model,
                metric_model: labels.model,
                alias: labels.alias,
                attempts: progress.attempts,
                exclude_reasoning,
                upstream_request_id,
                stream: wrapped,
            });
        }
        if !capability_failures.is_empty() && last_retryable.is_none() {
            return Err(RouterError::invalid(
                format!(
                    "No model can take this request: {}.",
                    capability_failures.join("; ")
                ),
                "model",
            ));
        }
        Err(last_retryable
            .unwrap_or_else(|| RouterError::unavailable("all configured routes are unavailable")))
    }

    fn target_runtime(&self, target: &str) -> Result<TargetRuntime, RouterError> {
        let (provider, model) = split_target(target)?;
        let config =
            self.config.providers.get(provider).ok_or_else(|| {
                RouterError::invalid(format!("unknown provider {provider}"), "model")
            })?;
        let server_key = self.provider_keys.get(provider).cloned();
        let adapter = self.adapters.get(provider).cloned().ok_or_else(|| {
            RouterError::unavailable(format!("provider adapter {provider} is unavailable"))
        })?;
        // Undeclared model IDs intentionally share a provider-default breaker.
        // This keeps attacker-controlled model strings from growing router
        // state while declared routes retain independent circuit state.
        let breaker_key = if self.config.models.contains_key(target) {
            target.to_owned()
        } else {
            format!("{provider}/*")
        };
        let breaker = self
            .breakers
            .get(&breaker_key)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RouterError::unavailable("provider circuit is unavailable"))?;
        Ok(TargetRuntime {
            provider: provider.into(),
            model: model.into(),
            kind: config.kind,
            config: config.clone(),
            server_key,
            adapter,
            breaker,
        })
    }
}

/// How long a refusal for want of credit counts against a provider that
/// nobody asked since ([`Router::out_of_credit`]).
pub const OUT_OF_CREDIT_FOR: Duration = Duration::from_secs(15 * 60);

/// What the router's users read when the provider account behind the
/// router's own key has no credit left: they can't top it up themselves.
pub const OWN_ACCOUNT_OUT_OF_CREDIT: &str = "This router's account with the provider has run out of credit, so this model can't answer until the account is topped up. Choose a model from another provider meanwhile.";

/// A provider's refusal worded for whoever holds the key it refused. A
/// caller's own key keeps the provider transport's words; the router's own
/// key is not theirs to top up or re-plan.
fn for_key(mut error: RouterError, own_key: bool) -> RouterError {
    if !own_key {
        return error;
    }
    if error.is_out_of_credit() {
        error.status = http::StatusCode::SERVICE_UNAVAILABLE;
        error.body.message = OWN_ACCOUNT_OUT_OF_CREDIT.into();
        // Another target of an alias may well answer.
        error.retryable = true;
    } else if let Some(rest) = error
        .body
        .message
        .strip_prefix("The provider is rate limiting this key.")
    {
        error.body.message = format!("The provider is rate limiting the router's key.{rest}");
    }
    error
}

/// The refusal while a target's circuit is open: its last requests failed in
/// a row, so the router holds the next ones back until the cooldown ends.
fn resting(breaker: &CircuitBreaker) -> RouterError {
    let wait = breaker.reopens_in().map_or(1, |wait| wait.as_secs().max(1));
    let unit = if wait == 1 { "second" } else { "seconds" };
    let mut error = RouterError::unavailable(format!(
        "This model's provider failed several requests in a row, so the router is holding requests to it for a moment. Try again in {wait} {unit}, or choose another model."
    ));
    error.retry_after_secs =
        std::num::NonZeroU16::new(u16::try_from(wait).unwrap_or(u16::MAX).max(1));
    error
}

/// The class of a failure after the provider accepted the request. Transport
/// errors and idle deadlines classify themselves; anything else (a broken,
/// malformed, or error-reporting stream) is `Other`.
fn stream_failure(error: &RouterError) -> UpstreamFailure {
    error.upstream_failure.unwrap_or(UpstreamFailure::Other)
}

pub struct AuthStore {
    authentication_required: bool,
    bootstrap_digests: Vec<[u8; 32]>,
    metrics_token_digest: Option<[u8; 32]>,
    runtime_keys: DashMap<String, RuntimeRouterKey>,
    runtime_key_management: Mutex<()>,
    max_runtime_keys: usize,
    pub allow_upstream_key_header: bool,
}

struct RuntimeRouterKey {
    digest: [u8; 32],
    label: String,
    created_at: u64,
    last_used_at: AtomicU64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeRouterKeyInfo {
    pub id: String,
    pub label: String,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
}

impl AuthStore {
    pub fn from_config(config: &AppConfig) -> Result<Self, RouterError> {
        let mut digests = Vec::with_capacity(config.auth.router_key_envs.len());
        let authentication_required = config.auth.requires_key();
        if authentication_required && config.auth.router_key_envs.is_empty() {
            return Err(RouterError::invalid(
                "authentication requires at least one router key",
                "auth.router_key_envs",
            ));
        }
        for name in config
            .auth
            .router_key_envs
            .iter()
            .filter(|_| authentication_required)
        {
            let key = std::env::var(name).map_err(|_| {
                RouterError::invalid(
                    format!("required secret environment variable {name} is not set"),
                    "auth.router_key_envs",
                )
            })?;
            digests.push(digest(&key));
        }
        let metrics_token_digest = match config
            .auth
            .metrics_token_env
            .as_ref()
            .filter(|_| authentication_required)
        {
            Some(name) => {
                let token = std::env::var(name).map_err(|_| {
                    RouterError::invalid(
                        format!("required secret environment variable {name} is not set"),
                        "auth.metrics_token_env",
                    )
                })?;
                // An empty token would make `Authorization: Bearer ` a credential.
                if token.is_empty() {
                    return Err(RouterError::invalid(
                        format!("secret environment variable {name} is empty"),
                        "auth.metrics_token_env",
                    ));
                }
                Some(digest(&token))
            }
            None => None,
        };
        Ok(Self {
            authentication_required,
            bootstrap_digests: digests,
            metrics_token_digest,
            runtime_keys: DashMap::new(),
            runtime_key_management: Mutex::new(()),
            max_runtime_keys: config.web_ui.max_runtime_keys,
            allow_upstream_key_header: config.auth.allow_upstream_key_header,
        })
    }

    #[must_use]
    pub fn from_keys<'a>(
        keys: impl IntoIterator<Item = &'a str>,
        allow_upstream_key_header: bool,
    ) -> Self {
        Self {
            authentication_required: true,
            bootstrap_digests: keys.into_iter().map(digest).collect(),
            metrics_token_digest: None,
            runtime_keys: DashMap::new(),
            runtime_key_management: Mutex::new(()),
            max_runtime_keys: 64,
            allow_upstream_key_header,
        }
    }

    /// Also accept `token` on `/metrics` only, as `auth.metrics_token_env` does.
    #[must_use]
    pub fn with_metrics_token(mut self, token: &str) -> Self {
        self.metrics_token_digest = Some(digest(token));
        self
    }

    #[must_use]
    pub fn authentication_required(&self) -> bool {
        self.authentication_required
    }

    #[must_use]
    pub fn authenticate(&self, candidate: &str) -> bool {
        let candidate = digest(candidate);
        let mut matched = false;
        for expected in &self.bootstrap_digests {
            matched |= bool::from(expected.ct_eq(&candidate));
        }
        let now = unix_time();
        for record in &self.runtime_keys {
            let key_matches = bool::from(record.digest.ct_eq(&candidate));
            if key_matches {
                record.last_used_at.store(now, Ordering::Relaxed);
            }
            matched |= key_matches;
        }
        matched
    }

    /// `/metrics` accepts any router key or the dedicated scrape token. The
    /// scrape token is never accepted by `authenticate`.
    #[must_use]
    pub fn authenticate_metrics(&self, candidate: &str) -> bool {
        let scrape_token = self
            .metrics_token_digest
            .is_some_and(|expected| bool::from(expected.ct_eq(&digest(candidate))));
        self.authenticate(candidate) | scrape_token
    }

    pub fn add_runtime_key(
        &self,
        id: String,
        label: String,
        secret: &str,
    ) -> Result<(), RouterError> {
        let _management = self
            .runtime_key_management
            .lock()
            .expect("runtime key management lock poisoned");
        if self.runtime_keys.len() >= self.max_runtime_keys {
            return Err(RouterError::new(
                http::StatusCode::CONFLICT,
                "runtime router key limit reached",
                "invalid_request_error",
                "runtime_key_limit",
            ));
        }
        if self.runtime_keys.contains_key(&id) {
            return Err(RouterError::new(
                http::StatusCode::CONFLICT,
                "runtime router key identifier already exists",
                "invalid_request_error",
                "runtime_key_exists",
            ));
        }
        self.runtime_keys.insert(
            id,
            RuntimeRouterKey {
                digest: digest(secret),
                label,
                created_at: unix_time(),
                last_used_at: AtomicU64::new(0),
            },
        );
        Ok(())
    }

    #[must_use]
    pub fn remove_runtime_key(&self, id: &str) -> bool {
        let _management = self
            .runtime_key_management
            .lock()
            .expect("runtime key management lock poisoned");
        self.runtime_keys.remove(id).is_some()
    }

    #[must_use]
    pub fn runtime_keys(&self) -> Vec<RuntimeRouterKeyInfo> {
        let mut keys = self
            .runtime_keys
            .iter()
            .map(|record| {
                let last_used_at = record.last_used_at.load(Ordering::Relaxed);
                RuntimeRouterKeyInfo {
                    id: record.key().clone(),
                    label: record.label.clone(),
                    created_at: record.created_at,
                    last_used_at: (last_used_at != 0).then_some(last_used_at),
                }
            })
            .collect::<Vec<_>>();
        keys.sort_unstable_by(|left, right| right.created_at.cmp(&left.created_at));
        keys
    }

    #[must_use]
    pub const fn bootstrap_key_count(&self) -> usize {
        self.bootstrap_digests.len()
    }

    #[must_use]
    pub const fn max_runtime_keys(&self) -> usize {
        self.max_runtime_keys
    }
}

fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// A capability as a person reads it, for refusals.
fn readable_feature(feature: &str) -> &str {
    match feature {
        "input_audio" => "audio",
        "pdf_or_pdf_text_extraction" => "PDF files",
        "function_tools" => "tools",
        "custom_tools" => "custom tools",
        "parallel_tools" => "parallel tool calls",
        "structured_outputs" => "a JSON schema for its answer",
        "opaque_reasoning" => "reasoning carried over from another provider",
        "logprobs" => "log probabilities",
        "multiple_choices" => "several answers at once",
        "audio_output" => "spoken answers",
        other => other,
    }
}
#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use router_protocol::ModelObject;

    use super::AuthStore;

    #[tokio::test]
    async fn customer_key_failures_do_not_poison_shared_provider_circuits() {
        use super::*;
        use secrecy::ExposeSecret;
        struct Keys;
        #[async_trait]
        impl ProviderAdapter for Keys {
            async fn stream(
                &self,
                _: &str,
                _: ChatCompletionRequest,
                _: crate::Capabilities,
                key: Option<&SecretString>,
                _: CancellationToken,
            ) -> Result<EventStream, RouterError> {
                if key.is_some_and(|k| k.expose_secret() == "customer-limited") {
                    return Err(RouterError::upstream(
                        http::StatusCode::TOO_MANY_REQUESTS,
                        "provider quota exhausted",
                    ));
                }
                Ok(Box::pin(futures::stream::iter([Ok(
                    ProviderEvent::TextDelta {
                        index: 0,
                        text: "ok".into(),
                    },
                )])))
            }
        }
        let config: AppConfig=serde_json::from_value(serde_json::json!({"providers":{"test":{"kind":"openai-compatible","base_url":"https://example.test/v1"}}})).unwrap();
        let router = Router::with_provider_keys(
            config,
            HashMap::from([("test".into(), Arc::new(Keys) as Arc<dyn ProviderAdapter>)]),
            HashMap::from([("test".into(), SecretString::from("system-key"))]),
        )
        .unwrap();
        let request: ChatCompletionRequest = serde_json::from_value(
            serde_json::json!({"model":"test/model","messages":[{"role":"user","content":"hi"}]}),
        )
        .unwrap();
        for _ in 0..5 {
            assert!(
                router
                    .route(
                        request.clone(),
                        Some(SecretString::from("customer-limited")),
                        CancellationToken::new()
                    )
                    .await
                    .is_err()
            );
        }
        assert!(
            router
                .circuit_states()
                .iter()
                .all(|(_, state)| *state == CircuitState::Closed)
        );
        assert!(
            router
                .route(request, None, CancellationToken::new())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn openrouter_takes_back_reasoning_from_the_vendors_it_serves() {
        use super::*;
        struct Answers;
        #[async_trait]
        impl ProviderAdapter for Answers {
            async fn stream(
                &self,
                _: &str,
                _: ChatCompletionRequest,
                _: crate::Capabilities,
                _: Option<&SecretString>,
                _: CancellationToken,
            ) -> Result<EventStream, RouterError> {
                Ok(Box::pin(futures::stream::iter([Ok(
                    ProviderEvent::TextDelta {
                        index: 0,
                        text: "ok".into(),
                    },
                )])))
            }
        }
        let capabilities = serde_json::json!({"text":true,"streaming":true,"function_tools":true,"reasoning":true,"opaque_reasoning":true});
        let config: AppConfig = serde_json::from_value(serde_json::json!({"providers":{
            "openrouter":{"kind":"openai-compatible","base_url":"https://openrouter.ai/api/v1","capabilities":capabilities},
            "other":{"kind":"openai-compatible","base_url":"https://models.example/v1","capabilities":capabilities}
        }})).unwrap();
        let adapter = Arc::new(Answers) as Arc<dyn ProviderAdapter>;
        let router = Router::with_provider_keys(
            config,
            HashMap::from([
                ("openrouter".into(), adapter.clone()),
                ("other".into(), adapter),
            ]),
            HashMap::from([
                ("openrouter".into(), SecretString::from("k")),
                ("other".into(), SecretString::from("k")),
            ]),
        )
        .unwrap();
        // Gemini's reasoning, as OpenRouter streamed it in an earlier answer.
        let request = |model: &str| -> ChatCompletionRequest {
            serde_json::from_value(serde_json::json!({"model": model, "messages": [
                {"role":"user","content":"hi"},
                {"role":"assistant","content":"hello","reasoning_details":[{"type":"reasoning.encrypted","data":"sig","format":"google-gemini-v1","index":0}]},
                {"role":"user","content":"again"}
            ]})).unwrap()
        };
        assert!(
            router
                .route(
                    request("openrouter/google/gemini-3.8-flash"),
                    None,
                    CancellationToken::new()
                )
                .await
                .is_ok()
        );
        assert!(
            router
                .route(
                    request("other/gemini-3.8-flash"),
                    None,
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn first_event_deadline_and_cancellation_cover_response_headers() {
        use super::*;
        struct Waiting {
            headers: bool,
        }
        #[async_trait]
        impl ProviderAdapter for Waiting {
            async fn stream(
                &self,
                _: &str,
                _: ChatCompletionRequest,
                _: crate::Capabilities,
                _: Option<&SecretString>,
                _: CancellationToken,
            ) -> Result<EventStream, RouterError> {
                if self.headers {
                    std::future::pending::<()>().await;
                }
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        for (headers, cancelled) in [(true, false), (false, false), (true, true), (false, true)] {
            let config: AppConfig = serde_json::from_value(serde_json::json!({
                "auth":{"router_key_envs":["TEST_KEY"]},
                "server":{"first_byte_timeout_ms":if cancelled { 5000 } else { 25 }},
                "providers":{"slow":{"kind":"openai-compatible","base_url":"https://example.test/v1"}}
            })).unwrap();
            let router = Router::with_provider_keys(
                config,
                HashMap::from([(
                    "slow".into(),
                    Arc::new(Waiting { headers }) as Arc<dyn ProviderAdapter>,
                )]),
                HashMap::from([("slow".into(), SecretString::from("fixture-key"))]),
            )
            .unwrap();
            let cancel = CancellationToken::new();
            if cancelled {
                let child = cancel.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    child.cancel();
                });
            }
            let request = serde_json::from_value(serde_json::json!({"model":"slow/model", "messages":[{"role":"user","content":"hi"}]})).unwrap();
            let result =
                tokio::time::timeout(Duration::from_secs(1), router.route(request, None, cancel))
                    .await
                    .expect("headers and first-event waits must both be bounded");
            let Err(error) = result else {
                panic!("a waiting provider cannot complete")
            };
            assert_eq!(
                error.body.code,
                if cancelled {
                    "request_cancelled"
                } else {
                    "upstream_timeout"
                }
            );
            assert!(
                !error.retryable,
                "do not duplicate a potentially accepted generation"
            );
        }
    }

    #[tokio::test]
    async fn model_refresh_coalesces_and_preserves_last_success_on_failure() {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Catalog {
            calls: AtomicUsize,
            result: Mutex<Option<Vec<ModelObject>>>,
        }
        #[async_trait]
        impl ProviderAdapter for Catalog {
            async fn discover_models(
                &self,
                _: &ProviderConfig,
                _: Option<&SecretString>,
            ) -> Option<Vec<ModelObject>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.result.lock().unwrap().clone()
            }
            async fn stream(
                &self,
                _: &str,
                _: ChatCompletionRequest,
                _: crate::Capabilities,
                _: Option<&SecretString>,
                _: CancellationToken,
            ) -> Result<EventStream, RouterError> {
                unreachable!("model discovery must not invoke chat")
            }
        }
        let model: ModelObject = serde_json::from_value(serde_json::json!({"id":"brand-new-model","object":"model","created":0,"owned_by":"upstream","context_window":1_000_000})).unwrap();
        let adapter = Arc::new(Catalog {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Some(vec![model])),
        });
        let config: AppConfig = serde_json::from_value(serde_json::json!({"auth":{"router_key_envs":["TEST_KEY"]},"providers":{"custom":{"kind":"openai-compatible","base_url":"https://example.test/v1"}}})).unwrap();
        let router = Router::with_provider_keys(
            config,
            HashMap::from([("custom".into(), adapter.clone() as Arc<dyn ProviderAdapter>)]),
            HashMap::new(),
        )
        .unwrap();
        futures::join!(router.refresh_models(), router.refresh_models());
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
        assert_eq!(router.models(0)[0].id, "custom/brand-new-model");
        assert_eq!(router.models(0)[0].metadata["context_window"], 1_000_000);
        *adapter.result.lock().unwrap() = None;
        *router.model_refresh.lock().await = None;
        router.refresh_models().await;
        assert_eq!(
            router.models(0).len(),
            1,
            "transient errors retain the last complete catalog"
        );
        *adapter.result.lock().unwrap() = Some(Vec::new());
        *router.model_refresh.lock().await = None;
        router.refresh_models().await;
        assert!(
            router.models(0).is_empty(),
            "successful empty catalog removes discovered models"
        );
    }

    /// A provider whose catalog the test sets, answering every chat with
    /// `answer` (an upstream 404 when it is `None`).
    struct Listed {
        catalog: Mutex<Option<Vec<ModelObject>>>,
        answer: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl super::ProviderAdapter for Listed {
        async fn discover_models(
            &self,
            _: &crate::ProviderConfig,
            _: Option<&secrecy::SecretString>,
        ) -> Option<Vec<ModelObject>> {
            self.catalog.lock().unwrap().clone()
        }
        async fn stream(
            &self,
            _: &str,
            _: router_protocol::ChatCompletionRequest,
            _: crate::Capabilities,
            _: Option<&secrecy::SecretString>,
            _: tokio_util::sync::CancellationToken,
        ) -> Result<super::EventStream, crate::RouterError> {
            let Some(text) = self.answer else {
                return Err(crate::RouterError::upstream(
                    http::StatusCode::NOT_FOUND,
                    "upstream returned HTTP 404 (model_not_found)",
                ));
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                super::ProviderEvent::TextDelta {
                    index: 0,
                    text: text.into(),
                },
            )])))
        }
    }

    fn listed(id: &str, created: u64, metadata: serde_json::Value) -> ModelObject {
        let mut entry =
            serde_json::json!({"id": id, "object": "model", "created": created, "owned_by": ""});
        entry
            .as_object_mut()
            .unwrap()
            .extend(metadata.as_object().unwrap().clone());
        serde_json::from_value(entry).unwrap()
    }

    fn listed_router(config: serde_json::Value, adapter: Arc<Listed>) -> super::Router {
        let config: crate::AppConfig = serde_json::from_value(config).unwrap();
        super::Router::with_provider_keys(
            config,
            HashMap::from([("p".into(), adapter as Arc<dyn super::ProviderAdapter>)]),
            HashMap::from([("p".into(), secrecy::SecretString::from("k"))]),
        )
        .unwrap()
    }

    async fn refresh(router: &super::Router) {
        *router.model_refresh.lock().await = None;
        router.refresh_models().await;
    }

    #[tokio::test]
    async fn a_declared_model_the_catalog_no_longer_lists_is_not_offered() {
        let adapter = Arc::new(Listed {
            catalog: Mutex::new(Some(vec![listed("gpt-7", 2, serde_json::json!({}))])),
            answer: Some("ok"),
        });
        let router = listed_router(
            serde_json::json!({"auth":{"enabled":false},
                "providers":{"p":{"kind":"openai-compatible","base_url":"https://example.test/v1"}},
                "models":{"p/gpt-old":{},"p/gpt-kept":{},"p/gpt-7":{}},
                "aliases":{"kept":{"targets":["p/gpt-kept"]}}}),
            adapter.clone(),
        );
        let ids = |router: &super::Router| {
            router
                .models(0)
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>()
        };
        // Before any catalog read every declared model is offered.
        assert_eq!(ids(&router), ["kept", "p/gpt-7", "p/gpt-kept", "p/gpt-old"]);
        refresh(&router).await;
        // An alias still targets p/gpt-kept, so it stays.
        assert_eq!(ids(&router), ["kept", "p/gpt-7", "p/gpt-kept"]);
        // A failed read keeps the last list, and with it the same answer.
        *adapter.catalog.lock().unwrap() = None;
        refresh(&router).await;
        assert_eq!(ids(&router), ["kept", "p/gpt-7", "p/gpt-kept"]);
        // A model that disappears from the catalog leaves the list.
        *adapter.catalog.lock().unwrap() = Some(vec![listed("gpt-8", 3, serde_json::json!({}))]);
        refresh(&router).await;
        assert_eq!(ids(&router), ["kept", "p/gpt-8", "p/gpt-kept"]);
        // An empty catalog proves nothing about declared models.
        *adapter.catalog.lock().unwrap() = Some(Vec::new());
        refresh(&router).await;
        assert_eq!(ids(&router), ["kept", "p/gpt-7", "p/gpt-kept", "p/gpt-old"]);
        // A model no longer listed is still sent upstream when asked for.
        let request = serde_json::from_value(
            serde_json::json!({"model":"p/gpt-old","messages":[{"role":"user","content":"hi"}]}),
        )
        .unwrap();
        assert!(
            router
                .route(request, None, tokio_util::sync::CancellationToken::new())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn the_catalog_decides_images_when_no_model_settings_do() {
        let adapter = Arc::new(Listed {
            catalog: Mutex::new(Some(vec![
                listed(
                    "text-only",
                    1,
                    serde_json::json!({"supports_vision": false}),
                ),
                listed("sees", 1, serde_json::json!({"supports_vision": true})),
            ])),
            answer: Some("ok"),
        });
        let router = listed_router(
            serde_json::json!({"auth":{"enabled":false},
                "providers":{"p":{"kind":"openai-compatible","base_url":"https://example.test/v1"}},
                "models":{"p/declared":{"capabilities":{"text":true,"streaming":true,"images":true}}}}),
            adapter.clone(),
        );
        refresh(&router).await;
        let picture = |model: &str| -> router_protocol::ChatCompletionRequest {
            serde_json::from_value(
                serde_json::json!({"model": model, "messages":[{"role":"user","content":[
                    {"type":"text","text":"what is this"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}
                ]}]}),
            )
            .unwrap()
        };
        let route = |model: &'static str| {
            let router = &router;
            async move {
                router
                    .route(
                        picture(model),
                        None,
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await
            }
        };
        let Err(error) = route("p/text-only").await else {
            panic!("a text-only model must not be sent images");
        };
        assert_eq!(error.body.code, "invalid_request");
        assert!(
            error.body.message
                == "No model can take this request: p/text-only doesn't take images.",
            "{}",
            error.body.message
        );
        // An openai-compatible provider reads no images by default; its
        // catalog says this model does.
        assert!(route("p/sees").await.is_ok());
        // Model settings in the configuration win over the catalog.
        assert!(route("p/declared").await.is_ok());
    }

    #[tokio::test]
    async fn a_retired_model_error_names_models_the_provider_lists() {
        let adapter = Arc::new(Listed {
            catalog: Mutex::new(Some(vec![
                listed("gpt-7", 9, serde_json::json!({})),
                listed("gpt-7-mini", 8, serde_json::json!({})),
                listed("o5", 7, serde_json::json!({})),
                listed("embedder", 1, serde_json::json!({})),
            ])),
            answer: None,
        });
        let router = listed_router(
            serde_json::json!({"auth":{"enabled":false},
                "providers":{"p":{"kind":"openai-compatible","base_url":"https://example.test/v1"}}}),
            adapter.clone(),
        );
        let ask = |model: &str| -> router_protocol::ChatCompletionRequest {
            serde_json::from_value(
                serde_json::json!({"model": model, "messages":[{"role":"user","content":"hi"}]}),
            )
            .unwrap()
        };
        let cancel = tokio_util::sync::CancellationToken::new;
        // Without a catalog the error is as the provider gave it.
        let Err(error) = router.route(ask("p/gpt-6"), None, cancel()).await else {
            panic!("the provider refuses every model");
        };
        assert_eq!(
            error.body.message,
            "upstream returned HTTP 404 (model_not_found)"
        );
        refresh(&router).await;
        let Err(error) = router.route(ask("p/gpt-6"), None, cancel()).await else {
            panic!("the provider refuses every model");
        };
        assert_eq!(error.status, http::StatusCode::NOT_FOUND);
        assert_eq!(error.body.code, "upstream_404");
        assert_eq!(error.body.kind, "upstream_error");
        assert_eq!(
            error.body.message,
            "upstream returned HTTP 404 (model_not_found). p no longer lists gpt-6; try p/gpt-7, p/gpt-7-mini or p/o5."
        );
        let Err(error) = router.route(ask("p/gpt-7"), None, cancel()).await else {
            panic!("the provider refuses every model");
        };
        assert!(
            error
                .body
                .message
                .ends_with("p would not serve gpt-7; try p/gpt-7-mini, p/o5 or p/embedder."),
            "{}",
            error.body.message
        );
    }

    #[test]
    fn authenticates_digest_without_storing_plaintext() {
        let store = AuthStore::from_keys(["router-secret"], false);
        assert!(store.authenticate("router-secret"));
        assert!(!store.authenticate("provider-secret"));
    }

    #[test]
    fn metrics_token_reads_metrics_but_is_not_a_router_key() {
        let store =
            AuthStore::from_keys(["router-secret"], false).with_metrics_token("scrape-secret");
        assert!(store.authenticate_metrics("scrape-secret"));
        assert!(store.authenticate_metrics("router-secret"));
        assert!(!store.authenticate_metrics("other-secret"));
        assert!(!store.authenticate("scrape-secret"));
    }

    #[test]
    fn runtime_keys_are_hashed_listed_and_revocable() {
        let store = AuthStore::from_keys(["bootstrap"], false);
        store
            .add_runtime_key("key_1".into(), "Local UI".into(), "runtime-secret")
            .unwrap();
        assert!(store.authenticate("runtime-secret"));
        assert_eq!(store.runtime_keys()[0].label, "Local UI");
        assert!(store.runtime_keys()[0].last_used_at.is_some());
        assert!(store.remove_runtime_key("key_1"));
        assert!(!store.authenticate("runtime-secret"));
    }

    /// A provider refusing because its account has no credit: the router's
    /// own key reads as the router's account (and an alias moves on to its
    /// next target), a caller's own key as theirs, and no circuit opens to
    /// hide why every request fails.
    #[tokio::test]
    async fn an_account_out_of_credit_is_named_for_whoever_holds_the_key() {
        use super::*;
        struct Broke;
        #[async_trait]
        impl ProviderAdapter for Broke {
            async fn stream(
                &self,
                model: &str,
                _: ChatCompletionRequest,
                _: crate::Capabilities,
                _: Option<&SecretString>,
                _: CancellationToken,
            ) -> Result<EventStream, RouterError> {
                if model == "broke" {
                    return Err(RouterError::new(
                        http::StatusCode::PAYMENT_REQUIRED,
                        "The provider account behind this key has run out of credit.",
                        "upstream_error",
                        crate::PROVIDER_OUT_OF_CREDIT,
                    )
                    .with_upstream_detail(Some("Your credit balance is too low".into())));
                }
                Ok(Box::pin(futures::stream::iter([Ok(
                    ProviderEvent::TextDelta {
                        index: 0,
                        text: "ok".into(),
                    },
                )])))
            }
        }
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "providers": {
                "first": {"kind": "openai-compatible", "base_url": "https://first.test/v1"},
                "second": {"kind": "openai-compatible", "base_url": "https://second.test/v1"}
            },
            "aliases": {"steady": {"targets": ["first/broke", "second/fine"]}}
        }))
        .unwrap();
        let adapters = HashMap::from([
            ("first".into(), Arc::new(Broke) as Arc<dyn ProviderAdapter>),
            ("second".into(), Arc::new(Broke) as Arc<dyn ProviderAdapter>),
        ]);
        let router = Router::with_provider_keys(
            config,
            adapters,
            HashMap::from([
                ("first".into(), SecretString::from("router-key")),
                ("second".into(), SecretString::from("router-key")),
            ]),
        )
        .unwrap();
        let request = |model: &str| -> ChatCompletionRequest {
            serde_json::from_value(serde_json::json!({
                "model": model, "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap()
        };
        for _ in 0..6 {
            let error = router
                .route(request("first/broke"), None, CancellationToken::new())
                .await
                .err()
                .unwrap();
            assert_eq!(error.status, http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(error.body.code, crate::PROVIDER_OUT_OF_CREDIT);
            assert_eq!(error.body.message, OWN_ACCOUNT_OUT_OF_CREDIT);
            assert_eq!(
                error.upstream_detail(),
                Some("Your credit balance is too low")
            );
        }
        assert!(
            router
                .circuit_states()
                .iter()
                .all(|(_, state)| *state == CircuitState::Closed),
            "{:?}",
            router.circuit_states()
        );
        // What can be suggested instead is a model of another provider, until
        // this one answers again.
        assert!(router.out_of_credit("first") && !router.out_of_credit("second"));
        let _ = router
            .route(request("first/fine"), None, CancellationToken::new())
            .await
            .ok()
            .unwrap();
        assert!(!router.out_of_credit("first"));
        let answered = router
            .route(request("steady"), None, CancellationToken::new())
            .await
            .ok()
            .unwrap();
        assert_eq!(
            (answered.provider.as_str(), answered.attempts),
            ("second", 2)
        );
        let error = router
            .route(
                request("first/broke"),
                Some(SecretString::from("customer-key")),
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.status, http::StatusCode::PAYMENT_REQUIRED);
        assert_eq!(
            error.body.message,
            "The provider account behind this key has run out of credit."
        );
        // A caller's own account says nothing of the router's.
        assert!(!router.out_of_credit("second"));
        router
            .route(
                request("second/broke"),
                Some(SecretString::from("customer-key")),
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert!(!router.out_of_credit("second"));
    }

    /// An open circuit says what happened and when to try again, and sends
    /// that wait as `Retry-After`.
    #[tokio::test]
    async fn an_open_circuit_says_when_to_try_again() {
        use super::*;
        struct Down;
        #[async_trait]
        impl ProviderAdapter for Down {
            async fn stream(
                &self,
                _: &str,
                _: ChatCompletionRequest,
                _: crate::Capabilities,
                _: Option<&SecretString>,
                _: CancellationToken,
            ) -> Result<EventStream, RouterError> {
                Err(RouterError::upstream(
                    http::StatusCode::BAD_GATEWAY,
                    "upstream returned HTTP 502",
                ))
            }
        }
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "providers": {"down": {"kind": "openai-compatible", "base_url": "https://down.test/v1"}}
        }))
        .unwrap();
        let router = Router::with_provider_keys(
            config,
            HashMap::from([("down".into(), Arc::new(Down) as Arc<dyn ProviderAdapter>)]),
            HashMap::from([("down".into(), SecretString::from("router-key"))]),
        )
        .unwrap();
        let request: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model": "down/model", "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        for _ in 0..3 {
            let error = router
                .route(request.clone(), None, CancellationToken::new())
                .await
                .err()
                .unwrap();
            assert_eq!(error.body.code, "upstream_502");
        }
        let error = router
            .route(request, None, CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.status, http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            error
                .body
                .message
                .starts_with("This model's provider failed several requests in a row"),
            "{}",
            error.body.message
        );
        let wait: u64 = error.retry_after_header().unwrap().parse().unwrap();
        assert!((1..=30).contains(&wait), "{wait}");
        assert!(error.body.message.contains(&format!(
            "Try again in {wait} {}",
            if wait == 1 { "second," } else { "seconds," }
        )));
    }
}
