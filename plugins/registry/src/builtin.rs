//! Built-in factories for the adapters that still live in `hofund-provider`.
//!
//! The daemon looks every wire up here. Chat, Responses, Messages, and
//! Generative each validate their own option schema and then call the
//! adapter. Chat, Responses, Messages, and Generative calls go through the SDK
//! transport. A later pull request can move one adapter into its own plugin crate.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;

use hofund_plugin_api::{
    BuildError, Completion as PluginCompletion, ConfigError, CountOutcome as PluginCount,
    CredentialStyle, DynUpstreamFactory, HeaderName, HostContext, HttpHandle, ListKind, ModelSpec,
    PluginError, PluginId, ProtocolId, RawTable, RawValue, Request, Schema, SecretString,
    UpstreamFactory, UpstreamProvider, UpstreamSpec, ValidConfig,
};
use hofund_plugin_sdk::async_trait;
use hofund_plugin_sdk::wire::{self, Target};
use hofund_provider::{
    Anthropic, Completion as ProviderCompletion, CountOutcome as ProviderCount, Credential,
    Endpoint, Generative, OpenAiCompat, OpenAiProtocol, Provider, ProviderError,
};
use hofund_quirks::named;

/// The built-in factory for `id`, if this crate owns that id.
#[must_use]
pub fn factory(id: &str) -> Option<Arc<dyn DynUpstreamFactory>> {
    match id {
        "openai-compat" => Some(Arc::new(OpenAiFactory)),
        "anthropic" => Some(Arc::new(AnthropicFactory)),
        "generative" => Some(Arc::new(GenerativeFactory)),
        _ => None,
    }
}

static OPENAI_SPEC: UpstreamSpec = UpstreamSpec::from_static(
    PluginId::from_static("openai-compat"),
    &[ProtocolId::OPENAI_CHAT, ProtocolId::OPENAI_RESPONSES],
    CredentialStyle::Bearer,
    ListKind::Live,
);

static ANTHROPIC_SPEC: UpstreamSpec = UpstreamSpec::from_static(
    PluginId::from_static("anthropic"),
    &[ProtocolId::ANTHROPIC_MESSAGES],
    CredentialStyle::XApiKey,
    ListKind::Live,
);

static GENERATIVE_SPEC: UpstreamSpec = UpstreamSpec::from_static(
    PluginId::from_static("generative"),
    &[ProtocolId::GENERATIVE_LANGUAGE],
    CredentialStyle::NamedHeader(hofund_plugin_api::HeaderName::new("x-goog-api-key")),
    ListKind::Live,
);

struct OpenAiFactory;
struct AnthropicFactory;
struct GenerativeFactory;

struct EndpointConfig {
    endpoint: Endpoint,
    protocol: Option<OpenAiProtocol>,
}

impl ValidConfig for EndpointConfig {}

impl UpstreamFactory for OpenAiFactory {
    type Config = EndpointConfig;

    fn spec(&self) -> &'static UpstreamSpec {
        &OPENAI_SPEC
    }

    fn config_schema(&self) -> Schema {
        empty_schema()
    }

    fn validate(&self, raw: &RawTable) -> Result<Self::Config, ConfigError> {
        let mut config = read_endpoint(UpstreamFactory::spec(self), raw, true)?;
        config.protocol = Some(read_protocol(raw, &config.endpoint.id)?);
        Ok(config)
    }

    fn build(
        &self,
        cfg: &Self::Config,
        host: &HostContext,
    ) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
        let protocol = cfg.protocol.unwrap_or(OpenAiProtocol::Chat);
        openai_compat(protocol, cfg.endpoint.clone(), host)
    }
}

/// Builds the `openai-compat` provider.
///
/// `execute` goes through the SDK transport on the host client. Counting,
/// listing, and probing stay on the adapter.
///
/// # Errors
///
/// Returns [`BuildError`] when the adapter rejects the endpoint.
#[doc(hidden)]
pub fn openai_compat(
    protocol: OpenAiProtocol,
    mut endpoint: Endpoint,
    host: &HostContext,
) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
    attach_client(&mut endpoint, host);
    let style = credential_style(endpoint.credential);
    let headers = endpoint.headers.clone();
    let quirks = endpoint.quirks;
    let preset = endpoint.preset.clone();
    let secret =
        (!endpoint.api_key.is_empty()).then(|| SecretString::from(endpoint.api_key.clone()));
    let allocation_quota_rate = matches!(endpoint.preset.as_deref(), Some("qwen" | "qwen-cn"));
    let stream_off = endpoint.stream_off;
    let zero_price_free = listed_zero_price_free(&endpoint);
    endpoint.zero_price_free = zero_price_free;
    let adapter = Arc::new(OpenAiCompat::new(protocol, endpoint).map_err(build_error)?);
    let bridged = Bridged {
        inner: adapter.clone(),
    };
    let base = adapter.direct_base();
    let wire = match protocol {
        OpenAiProtocol::Chat => ProtocolId::OPENAI_CHAT,
        OpenAiProtocol::Responses => ProtocolId::OPENAI_RESPONSES,
    };
    Ok(Arc::new(Direct {
        http: host.http().clone(),
        target: Target::new(wire, base)
            .credential(style)
            .headers(headers)
            .quirks(quirks)
            .preset(preset)
            .allocation_quota_rate(allocation_quota_rate)
            .missing_v1_retry(adapter.base_learning())
            .stream_off(stream_off),
        secret,
        counts: false,
        bridged,
        zero_price_free,
        catalog: Mutex::new(Vec::new()),
    }))
}

/// The `openai-compat` provider with every call on the adapter's own transport.
///
/// Parity tests compare it with [`openai_compat`].
///
/// # Errors
///
/// Returns [`BuildError`] when the adapter rejects the endpoint.
#[cfg(feature = "test-fixtures")]
#[doc(hidden)]
pub fn openai_compat_adapter(
    protocol: OpenAiProtocol,
    mut endpoint: Endpoint,
    host: &HostContext,
) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
    attach_client(&mut endpoint, host);
    let adapter = OpenAiCompat::new(protocol, endpoint).map_err(build_error)?;
    Ok(Arc::new(Bridged {
        inner: Arc::new(adapter),
    }))
}

/// The SDK header for a provider credential on Chat or Responses.
///
/// `Default` is the adapter's bearer token. Every other value names the same
/// header the adapter writes.
fn credential_style(credential: Credential) -> CredentialStyle {
    match credential {
        Credential::Default | Credential::Bearer => CredentialStyle::Bearer,
        Credential::ApiKey => CredentialStyle::ApiKey,
        Credential::XApiKey => CredentialStyle::XApiKey,
        Credential::MessagesBoth => CredentialStyle::MessagesBoth,
        Credential::GoogApiKey => CredentialStyle::NamedHeader(HeaderName::new("x-goog-api-key")),
    }
}

const GENERATIVE_LEVELS: &[(&str, &[&str])] = &[
    ("gemini-4-neon", &["low", "medium", "high", "xhigh"]),
    ("gemini-4-argon", &["low", "medium", "high"]),
];

fn generative_levels(model: &str) -> &'static [&'static str] {
    let bare = model.rsplit('/').next().unwrap_or(model);
    GENERATIVE_LEVELS
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(bare))
        .map_or(&[], |(_, levels)| levels)
}

fn fit_generative_effort(request: &mut Request, target: &Target) {
    if target.protocol() != ProtocolId::GENERATIVE_LANGUAGE
        || request.params.effort != Some(hofund_plugin_api::Effort::Xhigh)
    {
        return;
    }
    if !generative_levels(&request.model).contains(&"xhigh") {
        request.params.effort = Some(hofund_plugin_api::Effort::High);
    }
}

/// A provider whose `execute` goes through the SDK transport on the host
/// client. Counting goes there too when `counts` is set. Listing and probing
/// stay on the adapter.
struct Direct {
    http: HttpHandle,
    target: Target,
    secret: Option<SecretString>,
    counts: bool,
    bridged: Bridged,
    zero_price_free: bool,
    /// Last successful list. Refusal scoping reads this and does not fetch.
    catalog: Mutex<Vec<ModelSpec>>,
}

impl Direct {
    fn catalog(&self) -> Vec<ModelSpec> {
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[async_trait]
impl UpstreamProvider for Direct {
    async fn execute(
        &self,
        mut request: Request,
        inbound: ProtocolId,
    ) -> Result<PluginCompletion, PluginError> {
        fit_generative_effort(&mut request, &self.target);
        let model = request.model.clone();
        let result = wire::execute(
            &self.http,
            &self.target,
            self.secret.as_ref(),
            request,
            inbound,
        )
        .await;
        match result {
            Ok(completion) => Ok(completion),
            Err(error)
                if matches!(
                    self.target.protocol(),
                    ProtocolId::OPENAI_CHAT
                        | ProtocolId::OPENAI_RESPONSES
                        | ProtocolId::ANTHROPIC_MESSAGES
                ) =>
            {
                Err(scope_plugin_refusal(
                    &self.catalog(),
                    &model,
                    error,
                    self.zero_price_free,
                ))
            }
            Err(error) => Err(error),
        }
    }

    async fn count_input(
        &self,
        mut request: Request,
        inbound: ProtocolId,
    ) -> Result<PluginCount, PluginError> {
        if !self.counts {
            return self.bridged.count_input(request, inbound).await;
        }
        fit_generative_effort(&mut request, &self.target);
        wire::count_input(
            &self.http,
            &self.target,
            self.secret.as_ref(),
            request,
            inbound,
        )
        .await
    }

    async fn list_models(
        &self,
        query: &hofund_plugin_api::ListQuery,
    ) -> Result<hofund_plugin_api::ModelList, PluginError> {
        let list = self.bridged.list_models(query).await?;
        self.remember_listed(list.models());
        Ok(list)
    }

    fn remember_listed(&self, models: &[ModelSpec]) {
        *self
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = models.to_vec();
    }

    async fn forward(
        &self,
        path: &str,
        body: hofund_plugin_api::RawBody,
    ) -> Result<hofund_plugin_api::RawAnswer, PluginError> {
        wire::forward(&self.http, &self.target, self.secret.as_ref(), path, body).await
    }

    async fn probe(
        &self,
        query: &hofund_plugin_api::ProbeQuery,
    ) -> Result<hofund_plugin_api::ProbeReport, PluginError> {
        self.bridged.probe(query).await
    }

    fn attempt_base(&self) -> String {
        self.target.current_base()
    }

    fn attempt_protocol(&self) -> String {
        self.target.protocol().as_str().to_owned()
    }
}

fn scope_plugin_refusal(
    models: &[ModelSpec],
    model: &str,
    error: PluginError,
    zero_price_free: bool,
) -> PluginError {
    let quota_or_credit =
        error.kind() == hofund_plugin_api::PluginErrorKind::Quota || error.is_credit();
    if !quota_or_credit && error.status() != Some(429) {
        return error;
    }
    if hofund_provider::catalog_scopes_refusal(models, model, quota_or_credit, zero_price_free) {
        error.with_model_scope()
    } else {
        error
    }
}

impl UpstreamFactory for AnthropicFactory {
    type Config = EndpointConfig;

    fn spec(&self) -> &'static UpstreamSpec {
        &ANTHROPIC_SPEC
    }

    fn config_schema(&self) -> Schema {
        empty_schema()
    }

    fn validate(&self, raw: &RawTable) -> Result<Self::Config, ConfigError> {
        read_endpoint(UpstreamFactory::spec(self), raw, false)
    }

    fn build(
        &self,
        cfg: &Self::Config,
        host: &HostContext,
    ) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
        anthropic(cfg.endpoint.clone(), host)
    }
}

/// Builds the `anthropic` provider.
///
/// `execute` and `count_input` go through the SDK transport on the host client.
/// Listing and probing stay on the adapter.
///
/// # Errors
///
/// Returns [`BuildError`] when the adapter rejects the endpoint.
#[doc(hidden)]
pub fn anthropic(
    mut endpoint: Endpoint,
    host: &HostContext,
) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
    attach_client(&mut endpoint, host);
    let style = messages_credential_style(endpoint.credential);
    let headers = endpoint.headers.clone();
    let quirks = endpoint.quirks;
    let preset = endpoint.preset.clone();
    let zero_price_free = listed_zero_price_free(&endpoint);
    let stream_off = endpoint.stream_off;
    endpoint.zero_price_free = zero_price_free;
    let secret =
        (!endpoint.api_key.is_empty()).then(|| SecretString::from(endpoint.api_key.clone()));
    let adapter = Arc::new(Anthropic::new(endpoint).map_err(build_error)?);
    let bridged = Bridged {
        inner: adapter.clone(),
    };
    let base = adapter.direct_base().to_owned();
    Ok(Arc::new(Direct {
        http: host.http().clone(),
        target: Target::new(ProtocolId::ANTHROPIC_MESSAGES, &base)
            .credential(style)
            .headers(headers)
            .quirks(quirks)
            .preset(preset)
            .classify_status(Arc::new(move |_status, _headers, _body, error| {
                hofund_plugin_sdk::account_off::messages_account_off(&base, error, false)
            }))
            .stream_off(stream_off),
        secret,
        counts: true,
        bridged,
        zero_price_free,
        catalog: Mutex::new(Vec::new()),
    }))
}

/// The `anthropic` provider with every call on the adapter's own transport.
///
/// Parity tests compare it with [`anthropic`].
///
/// # Errors
///
/// Returns [`BuildError`] when the adapter rejects the endpoint.
#[cfg(feature = "test-fixtures")]
#[doc(hidden)]
pub fn anthropic_adapter(
    mut endpoint: Endpoint,
    host: &HostContext,
) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
    attach_client(&mut endpoint, host);
    let adapter = Anthropic::new(endpoint).map_err(build_error)?;
    Ok(Arc::new(Bridged {
        inner: Arc::new(adapter),
    }))
}

/// The SDK header for a provider credential on Messages.
///
/// `Default` is the adapter's `x-api-key`. Every other value names the same
/// header the adapter writes.
fn messages_credential_style(credential: Credential) -> CredentialStyle {
    match credential {
        Credential::Default => CredentialStyle::XApiKey,
        other => credential_style(other),
    }
}

impl UpstreamFactory for GenerativeFactory {
    type Config = EndpointConfig;

    fn spec(&self) -> &'static UpstreamSpec {
        &GENERATIVE_SPEC
    }

    fn config_schema(&self) -> Schema {
        empty_schema()
    }

    fn validate(&self, raw: &RawTable) -> Result<Self::Config, ConfigError> {
        read_endpoint(UpstreamFactory::spec(self), raw, false)
    }

    fn build(
        &self,
        cfg: &Self::Config,
        host: &HostContext,
    ) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
        generative(cfg.endpoint.clone(), host)
    }
}

/// Builds the `generative` provider.
///
/// `execute` and `count_input` go through the SDK transport on the host
/// client, at the base the adapter normalized. Listing and probing stay on the
/// adapter.
///
/// # Errors
///
/// Returns [`BuildError`] when the adapter rejects the endpoint.
#[doc(hidden)]
pub fn generative(
    mut endpoint: Endpoint,
    host: &HostContext,
) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
    attach_client(&mut endpoint, host);
    let style = generative_credential_style(endpoint.credential);
    let headers = endpoint.headers.clone();
    let quirks = endpoint.quirks;
    let preset = endpoint.preset.clone();
    let stream_off = endpoint.stream_off;
    let secret =
        (!endpoint.api_key.is_empty()).then(|| SecretString::from(endpoint.api_key.clone()));
    let adapter = Arc::new(Generative::new(endpoint).map_err(build_error)?);
    let target = Target::new(ProtocolId::GENERATIVE_LANGUAGE, adapter.base())
        .credential(style)
        .headers(headers)
        .quirks(quirks)
        .preset(preset)
        .stream_off(stream_off);
    Ok(Arc::new(Direct {
        http: host.http().clone(),
        target,
        secret,
        counts: true,
        bridged: Bridged { inner: adapter },
        zero_price_free: false,
        catalog: Mutex::new(Vec::new()),
    }))
}

/// The `generative` provider with every call on the adapter's own transport.
///
/// Parity tests compare it with [`generative`].
///
/// # Errors
///
/// Returns [`BuildError`] when the adapter rejects the endpoint.
#[cfg(feature = "test-fixtures")]
#[doc(hidden)]
pub fn generative_adapter(
    mut endpoint: Endpoint,
    host: &HostContext,
) -> Result<Arc<dyn UpstreamProvider>, BuildError> {
    attach_client(&mut endpoint, host);
    let adapter = Generative::new(endpoint).map_err(build_error)?;
    Ok(Arc::new(Bridged {
        inner: Arc::new(adapter),
    }))
}

/// The SDK header for a provider credential on Generative Language.
///
/// `Default` is the adapter's `x-goog-api-key`. Every other value names the
/// same header the adapter writes.
fn generative_credential_style(credential: Credential) -> CredentialStyle {
    match credential {
        Credential::Default => credential_style(Credential::GoogApiKey),
        other => credential_style(other),
    }
}

struct Bridged {
    inner: Arc<dyn Provider>,
}

#[async_trait]
impl UpstreamProvider for Bridged {
    async fn execute(
        &self,
        request: Request,
        inbound: ProtocolId,
    ) -> Result<PluginCompletion, PluginError> {
        let completion = self
            .inner
            .execute(request, inbound.as_str())
            .await
            .map_err(plugin_error)?;
        Ok(plugin_completion(completion))
    }

    async fn count_input(
        &self,
        request: Request,
        inbound: ProtocolId,
    ) -> Result<PluginCount, PluginError> {
        let outcome = self
            .inner
            .count_input(request, inbound.as_str())
            .await
            .map_err(plugin_error)?;
        Ok(match outcome {
            ProviderCount::Counted(tokens) => PluginCount::Counted(tokens),
            ProviderCount::Unsupported => PluginCount::Unsupported,
        })
    }

    async fn list_models(
        &self,
        query: &hofund_plugin_api::ListQuery,
    ) -> Result<hofund_plugin_api::ModelList, PluginError> {
        self.inner.list_models(query).await
    }

    async fn probe(
        &self,
        query: &hofund_plugin_api::ProbeQuery,
    ) -> Result<hofund_plugin_api::ProbeReport, PluginError> {
        self.inner.probe(query).await
    }
}

fn reject_options(raw: &RawTable, id: &str, protocol: bool) -> Result<(), ConfigError> {
    for key in raw.keys() {
        if !is_kernel(key, protocol) && !plan_option(raw, key) {
            return Err(
                ConfigError::new(format!("provider `{id}` has unknown option `{key}`"))
                    .with_path(key),
            );
        }
    }
    Ok(())
}

fn is_kernel(key: &str, protocol: bool) -> bool {
    matches!(
        key,
        "id" | "base_url"
            | "preset"
            | "api_key"
            | "credential"
            | "quirks"
            | "headers"
            | "region"
            | "stream_off"
    ) || (protocol && key == "protocol")
}

fn listed_zero_price_free(endpoint: &Endpoint) -> bool {
    endpoint.zero_price_free
        || endpoint
            .preset
            .as_deref()
            .is_some_and(|id| crate::find_preset(id).is_some_and(|(row, _)| row.zero_price_free))
}

fn plan_option(raw: &RawTable, key: &str) -> bool {
    let Some(RawValue::String(preset)) = raw.get("preset") else {
        return false;
    };
    match key {
        "access_key_id" | "secret_access_key" => {
            matches!(preset.as_str(), "volcengine" | "tencent-cloud")
        }
        "session_token" => matches!(preset.as_str(), "stepfun" | "stepfun-cn"),
        "organization" | "project" => matches!(preset.as_str(), "zhipu" | "zai"),
        "plan_quota_url" => matches!(
            preset.as_str(),
            "commandcode"
                | "kimi-code"
                | "kimi-code-cn"
                | "minimax"
                | "minimax-cn"
                | "ollama-cloud"
                | "opencode-go"
                | "stepfun"
                | "stepfun-cn"
                | "tencent-cloud"
                | "volcengine"
                | "zai"
                | "zhipu"
        ),
        _ => false,
    }
}

fn required_id<'a>(raw: &'a RawTable, spec: &UpstreamSpec) -> Result<&'a str, ConfigError> {
    match raw.get("id") {
        Some(RawValue::String(id)) if !id.is_empty() => Ok(id.as_str()),
        _ => Err(
            ConfigError::new(format!("`{}` provider has no `id`", spec.plugin().as_str()))
                .with_path("id"),
        ),
    }
}

/// The kernel factories take no options beyond the endpoint fields.
fn empty_schema() -> Schema {
    Schema::object(Vec::new(), &[]).expect("option schema")
}

fn attach_client(endpoint: &mut Endpoint, host: &HostContext) {
    let handle = host.http();
    let Some(pooled) = handle.pooled_client() else {
        return;
    };
    let Some(slot) = hofund_provider::pooled_client_slot(pooled.as_ref()) else {
        return;
    };
    endpoint.client_slot = Some(Arc::clone(&slot));
    if let Ok(guard) = slot.read() {
        endpoint.client = Some(guard.clone());
    }
    // Do not probe `fresh_client` here: it replaces the shared pool client and
    // would break connection reuse at every attach.
    let refresh = handle.clone();
    endpoint.client_refresh = Some(Arc::new(move || match refresh.fresh_client() {
        Some(Ok(any)) => hofund_provider::pooled_reqwest(any.as_ref())
            .ok_or_else(|| hofund_provider::ProviderError::connect("pooled client type mismatch")),
        Some(Err(error)) => Err(hofund_provider::ProviderError::connect(error.message())),
        None => Err(hofund_provider::ProviderError::connect(
            "no pooled client refresh",
        )),
    }));
}

fn read_endpoint(
    spec: &'static UpstreamSpec,
    raw: &RawTable,
    protocol: bool,
) -> Result<EndpointConfig, ConfigError> {
    let id = required_id(raw, spec)?;
    reject_options(raw, id, protocol)?;
    let base_url = required_string(raw, "base_url", id)?;
    let mut endpoint = Endpoint::new(id, base_url);
    if let Some(value) = optional_string(raw, "preset", id)? {
        endpoint.zero_price_free =
            crate::find_preset(&value).is_some_and(|(row, _)| row.zero_price_free);
        endpoint.preset = Some(value);
    }
    if let Some(value) = optional_string(raw, "api_key", id)? {
        endpoint.api_key = value;
    }
    if let Some(value) = optional_string(raw, "credential", id)? {
        endpoint.credential = read_credential(&value)?;
    }
    if let Some(value) = optional_string(raw, "quirks", id)? {
        endpoint.quirks = Some(
            named(&value)
                .ok_or_else(|| ConfigError::new("unknown quirk profile").with_path("quirks"))?,
        );
    }
    endpoint.headers = read_headers(raw)?;
    endpoint.stream_off = match raw.get("stream_off") {
        None => false,
        Some(RawValue::Boolean(value)) => *value,
        Some(_) => {
            return Err(ConfigError::new("stream_off must be a boolean").with_path("stream_off"));
        }
    };
    Ok(EndpointConfig {
        endpoint,
        protocol: None,
    })
}

fn read_protocol(raw: &RawTable, id: &str) -> Result<OpenAiProtocol, ConfigError> {
    match optional_string(raw, "protocol", id)? {
        Some(value) if value == "chat" => Ok(OpenAiProtocol::Chat),
        Some(value) if value == "responses" => Ok(OpenAiProtocol::Responses),
        Some(_) => {
            Err(ConfigError::new("protocol must be chat or responses").with_path("protocol"))
        }
        None => Err(ConfigError::new("protocol is required").with_path("protocol")),
    }
}

fn read_credential(value: &str) -> Result<Credential, ConfigError> {
    match value {
        "default" => Ok(Credential::Default),
        "bearer" => Ok(Credential::Bearer),
        "api-key" => Ok(Credential::ApiKey),
        "x-api-key" => Ok(Credential::XApiKey),
        "messages-both" => Ok(Credential::MessagesBoth),
        "goog-api-key" => Ok(Credential::GoogApiKey),
        _ => Err(ConfigError::new("unknown credential").with_path("credential")),
    }
}

fn read_headers(raw: &RawTable) -> Result<Vec<(String, String)>, ConfigError> {
    let Some(value) = raw.get("headers") else {
        return Ok(Vec::new());
    };
    let RawValue::Table(table) = value else {
        return Err(ConfigError::new("headers must be a table").with_path("headers"));
    };
    let mut headers = Vec::new();
    for (name, value) in table.iter() {
        let RawValue::String(text) = value else {
            return Err(ConfigError::new("header values must be strings").with_path("headers"));
        };
        headers.push((name.to_owned(), text.clone()));
    }
    Ok(headers)
}

fn required_string(raw: &RawTable, key: &str, id: &str) -> Result<String, ConfigError> {
    match optional_string(raw, key, id)? {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(ConfigError::new("missing string").with_path(key)),
    }
}

fn optional_string(raw: &RawTable, key: &str, id: &str) -> Result<Option<String>, ConfigError> {
    match raw.get(key) {
        None => Ok(None),
        Some(RawValue::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ConfigError::new(format!(
            "provider `{id}` option `{key}` must be a string"
        ))
        .with_path(key)),
    }
}

fn build_error(error: ProviderError) -> BuildError {
    BuildError::new(error.to_string())
}

fn plugin_error(error: ProviderError) -> PluginError {
    let retry_after = error.retry_after;
    let credit = error.is_credit();
    let cooldown = error.cools();
    let skip_failover_same_plugin = error.skips_failover_same_plugin();
    let account_restricted = error.is_account_restricted();
    let ordinary_failure = error.is_ordinary_failure();
    let subscription_suspended = error.is_subscription_suspended();
    let model_scoped = error.scopes_model();
    let status = error.status;
    let credit_message = credit.then(|| error.message.clone());
    let mut converted = match error.kind {
        hofund_provider::ProviderErrorKind::Connect => PluginError::connect(error.message),
        hofund_provider::ProviderErrorKind::Timeout => PluginError::timeout(error.message),
        hofund_provider::ProviderErrorKind::Transport => PluginError::transport(error.message),
        hofund_provider::ProviderErrorKind::Interrupted => PluginError::interrupted(error.message),
        hofund_provider::ProviderErrorKind::Status => {
            PluginError::status_error(error.status.unwrap_or(502), error.message)
        }
        hofund_provider::ProviderErrorKind::Decode => PluginError::decode(error.message),
        hofund_provider::ProviderErrorKind::Unsupported => PluginError::unsupported(error.message),
        hofund_provider::ProviderErrorKind::Auth => PluginError::auth(error.message),
        hofund_provider::ProviderErrorKind::Quota => match error.status {
            Some(status) => PluginError::quota_status(status, error.message),
            None => PluginError::quota(error.message),
        },
        hofund_provider::ProviderErrorKind::Config => PluginError::config(error.message),
        hofund_provider::ProviderErrorKind::Cancelled => PluginError::cancelled(error.message),
        hofund_provider::ProviderErrorKind::Io => PluginError::io(error.message),
        hofund_provider::ProviderErrorKind::Internal => PluginError::internal(error.message),
    };
    if let Some(message) = credit_message {
        converted = PluginError::credit_status(status.unwrap_or(402), message);
    }
    if !cooldown {
        converted = converted.without_cooldown();
    }
    if let Some(after) = retry_after {
        converted = converted.with_retry_after(after);
    }
    if skip_failover_same_plugin {
        converted = converted.skip_failover_same_plugin();
    }
    if account_restricted {
        converted = converted.account_restricted();
    }
    if ordinary_failure {
        converted = converted.ordinary_failure();
    }
    if subscription_suspended {
        converted = converted.subscription_suspended();
    }
    if model_scoped {
        converted = converted.with_model_scope();
    }
    converted
}

fn plugin_completion(completion: ProviderCompletion) -> PluginCompletion {
    let (codec, completion) = completion.split_produced();
    let mapped = match completion {
        ProviderCompletion::Unary(response) => PluginCompletion::Unary(response),
        ProviderCompletion::Stream(stream) => {
            PluginCompletion::Stream(Box::pin(stream.map(|item| item.map_err(plugin_error))))
        }
        ProviderCompletion::Raw(stream) => {
            PluginCompletion::Raw(hofund_plugin_api::BodyStream::from_stream(
                stream.map(|item| item.map_err(plugin_error)),
            ))
        }
        ProviderCompletion::Produced { inner, .. } => plugin_completion(*inner),
    };
    match codec {
        Some(codec) => mapped.produced(codec),
        None => mapped,
    }
}

#[cfg(test)]
mod tests {
    use super::{AnthropicFactory, GenerativeFactory, OpenAiFactory};
    use hofund_plugin_api::{RawTable, RawValue, UpstreamFactory};

    #[test]
    fn d234_plugin_error_keeps_account_restricted_after_credit_rewrite() {
        let marked = hofund_provider::ProviderError::status(403, "turned off").account_restricted();
        let plugin = super::plugin_error(marked);
        assert!(plugin.is_account_restricted());
        assert!(!plugin.is_ordinary_failure());
        assert!(!plugin.skips_failover_same_plugin());
        assert_eq!(plugin.status(), Some(403));

        let ordinary = hofund_provider::ProviderError::status(400, "relay copy").ordinary_failure();
        let plugin = super::plugin_error(ordinary);
        assert!(plugin.is_ordinary_failure());
        assert!(!plugin.is_account_restricted());

        let credit = hofund_provider::ProviderError::credit_status(402, "no credit");
        let plugin = super::plugin_error(credit);
        assert!(!plugin.is_account_restricted());
        assert!(plugin.is_credit());
    }

    #[test]
    fn d273_plugin_error_keeps_sibling_skip() {
        let marked = hofund_provider::ProviderError::status(405, "account restricted")
            .account_restricted()
            .skip_failover_same_plugin();
        let plugin = super::plugin_error(marked);
        assert!(plugin.is_account_restricted());
        assert!(plugin.skips_failover_same_plugin());
    }

    fn raw(id: &str) -> RawTable {
        let mut table = RawTable::new();
        table.insert("id", RawValue::String(id.to_owned()));
        table.insert(
            "base_url",
            RawValue::String("https://example.test".to_owned()),
        );
        table
    }

    #[test]
    fn preset_is_a_kernel_endpoint_field() {
        let mut openai = raw("mantle");
        openai.insert("preset", RawValue::String("bedrock-mantle".to_owned()));
        openai.insert("protocol", RawValue::String("chat".to_owned()));
        let config = UpstreamFactory::validate(&OpenAiFactory, &openai).expect("preset");
        assert_eq!(config.endpoint.preset.as_deref(), Some("bedrock-mantle"));
    }

    #[test]
    fn unknown_and_mistyped_options_name_the_provider_and_hide_the_value() {
        let mut openai = raw("primary");
        openai.insert(
            "unknown_secret_option",
            RawValue::String("SENTINEL-OPTION-VALUE".to_owned()),
        );
        let Err(error) = UpstreamFactory::validate(&OpenAiFactory, &openai) else {
            panic!("unknown option was accepted");
        };
        let text = error.to_string();
        assert!(
            text.contains("provider `primary` has unknown option `unknown_secret_option`"),
            "{text}"
        );
        assert!(!text.contains("SENTINEL-OPTION-VALUE"), "{text}");

        let mut mistyped = raw("primary");
        mistyped.insert("protocol", RawValue::String("chat".to_owned()));
        let mut nested = RawTable::new();
        nested.insert("leak", RawValue::String("SENTINEL-NESTED".to_owned()));
        mistyped.insert("api_key", RawValue::Table(nested));
        let Err(error) = UpstreamFactory::validate(&OpenAiFactory, &mistyped) else {
            panic!("wrong type was accepted");
        };
        let text = error.to_string();
        assert!(
            text.contains("provider `primary` option `api_key` must be a string"),
            "{text}"
        );
        assert!(!text.contains("SENTINEL-NESTED"), "{text}");
    }

    #[test]
    fn a_missing_empty_or_mistyped_id_is_rejected_before_options() {
        for id in [
            None,
            Some(RawValue::String(String::new())),
            Some(RawValue::Integer(1)),
        ] {
            let mut anthropic = match id {
                Some(id) => {
                    let mut table = raw("temporary");
                    table.insert("id", id);
                    table
                }
                None => RawTable::new(),
            };
            anthropic.insert(
                "unknown_option",
                RawValue::String("SENTINEL-UNKNOWN-OPTION".to_owned()),
            );
            let Err(error) = UpstreamFactory::validate(&AnthropicFactory, &anthropic) else {
                panic!("invalid id was accepted");
            };
            assert!(
                error
                    .to_string()
                    .contains("`anthropic` provider has no `id`"),
                "{error}"
            );
            assert!(!error.to_string().contains("SENTINEL-UNKNOWN-OPTION"));
        }
    }

    #[test]
    fn kernel_schemas_list_no_options() {
        for names in [
            UpstreamFactory::config_schema(&OpenAiFactory).field_names(),
            UpstreamFactory::config_schema(&AnthropicFactory).field_names(),
            UpstreamFactory::config_schema(&GenerativeFactory).field_names(),
        ] {
            assert!(names.is_empty(), "{names:?}");
        }
    }

    #[test]
    fn builtin_specs_advertise_live_model_lists() {
        use hofund_plugin_api::ListKind;
        for (id, kind) in [
            ("openai-compat", ListKind::Live),
            ("anthropic", ListKind::Live),
            ("generative", ListKind::Live),
        ] {
            assert_eq!(
                super::factory(id).expect("factory").spec().list_kind(),
                kind,
                "{id}"
            );
        }
    }

    #[test]
    fn d271_compiled_preset_turns_zero_price_free_on_for_go_only() {
        let (gated, _) = crate::find_preset("opencode-go").expect("go preset");
        assert!(gated.zero_price_free);
        let (other, _) = crate::find_preset("openai").expect("other preset");
        assert!(!other.zero_price_free);
    }

    #[tokio::test]
    async fn d271_go_zero_price_fallback_scopes_refusals_only_for_go() {
        use hofund_plugin_api::ProtocolId;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": [
                    {"id": "paid-model", "go": {"monthly_usage": {"go": 200}}},
                    {"id": "legacy-zero", "cost": {"text": {
                        "input": {"price": 0, "cache": {"read": 0, "write": 0}},
                        "output": {"price": 0}
                    }}}
                ]})),
            )
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_string(
                r#"{"error":{"message":"usage limit reached (weekly)","type":"rate_limit_error"}}"#,
            ))
            .expect(3)
            .mount(&server)
            .await;
        let root = tempfile::tempdir().expect("state");
        let host = hofund_kit_upstream::runtime_host(
            hofund_plugin_api::PluginId::from_static("d271"),
            "test-key",
            root.path(),
            hofund_kit_upstream::HttpLimits::new(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(2),
            ),
        )
        .expect("host");
        for (model, preset, scoped) in [
            ("paid-model", "opencode-go", true),
            ("legacy-zero", "opencode-go", true),
            ("legacy-zero", "other-relay", false),
        ] {
            let mut endpoint =
                hofund_provider::Endpoint::new("test", format!("{}/v1", server.uri()));
            endpoint.preset = Some(preset.to_owned());
            endpoint.zero_price_free = scoped;
            endpoint.api_key = "test-key".to_owned();
            let provider =
                super::openai_compat(hofund_provider::OpenAiProtocol::Chat, endpoint, &host)
                    .expect("provider");
            if scoped {
                provider
                    .list_models(&hofund_plugin_api::ListQuery::new())
                    .await
                    .expect("list");
            } else {
                let paid =
                    hofund_plugin_api::ModelSpec::new("paid-model", None).expect("paid model");
                let legacy_zero = hofund_plugin_api::ModelSpec::new("legacy-zero", None)
                    .expect("zero-priced model");
                provider.remember_listed(&[
                    paid.with_prices(1, 2, 0),
                    legacy_zero.with_prices(0, 0, 0),
                ]);
            }
            let result = provider
                .execute(
                    hofund_plugin_api::Request::new(model),
                    ProtocolId::OPENAI_CHAT,
                )
                .await;
            let error = match result {
                Ok(_) => panic!("refusal answered successfully"),
                Err(error) => error,
            };
            assert_eq!(error.scopes_model(), scoped, "{model} at {preset}");
        }
        server.verify().await;
    }

    fn d312_stream_request() -> hofund_plugin_api::Request {
        let mut request = hofund_plugin_api::Request::new("demo");
        request.stream = true;
        request
    }

    async fn d312_raw_bytes(completion: hofund_plugin_api::Completion) -> Vec<u8> {
        let hofund_plugin_api::Completion::Raw(mut body) = completion.peel() else {
            panic!("expected raw stream");
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next_chunk().await {
            bytes.extend_from_slice(&chunk.expect("chunk"));
        }
        bytes
    }

    #[tokio::test]
    async fn d312_direct_transport_rejects_a_non_api_success() {
        use hofund_plugin_api::ProtocolId;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<html><title>Relay</title></html>"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let root = tempfile::tempdir().expect("state");
        let host = hofund_kit_upstream::runtime_host(
            hofund_plugin_api::PluginId::from_static("d312-html"),
            "test-key",
            root.path(),
            hofund_kit_upstream::HttpLimits::default(),
        )
        .expect("host");
        let mut endpoint = hofund_provider::Endpoint::new("whole", format!("{}/v1", server.uri()));
        endpoint.stream_off = true;
        let provider = super::openai_compat(hofund_provider::OpenAiProtocol::Chat, endpoint, &host)
            .expect("provider");
        let error = match provider
            .execute(d312_stream_request(), ProtocolId::OPENAI_CHAT)
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("HTML success became a completion"),
        };
        assert_eq!(error.status(), Some(502));
        assert!(error.message().contains("not an API reply"));
    }

    #[tokio::test]
    async fn d312_direct_transport_learns_missing_v1_for_chat_and_responses() {
        use hofund_plugin_api::ProtocolId;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let root = tempfile::tempdir().expect("state");
        let host = hofund_kit_upstream::runtime_host(
            hofund_plugin_api::PluginId::from_static("d312-v1"),
            "test-key",
            root.path(),
            hofund_kit_upstream::HttpLimits::default(),
        )
        .expect("host");
        for (protocol, inbound, endpoint_path, success) in [
            (
                hofund_provider::OpenAiProtocol::Chat,
                ProtocolId::OPENAI_CHAT,
                "chat/completions",
                serde_json::json!({
                    "id": "chatcmpl-v1",
                    "object": "chat.completion",
                    "model": "demo",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "pong"},
                        "finish_reason": "stop"
                    }]
                }),
            ),
            (
                hofund_provider::OpenAiProtocol::Responses,
                ProtocolId::OPENAI_RESPONSES,
                "responses",
                serde_json::json!({
                    "id": "resp_v1",
                    "object": "response",
                    "status": "completed",
                    "model": "demo",
                    "output": [{
                        "id": "msg_v1",
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "pong"}]
                    }]
                }),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(format!("/{endpoint_path}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/html")
                        .set_body_string("<html><title>Relay</title></html>"),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path(format!("/v1/{endpoint_path}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(success))
                .expect(2)
                .mount(&server)
                .await;
            let mut endpoint = hofund_provider::Endpoint::new("whole", server.uri());
            endpoint.stream_off = true;
            let provider = super::openai_compat(protocol, endpoint, &host).expect("provider");
            let first = provider
                .execute(d312_stream_request(), inbound)
                .await
                .expect("retried reply");
            let second = provider
                .execute(d312_stream_request(), inbound)
                .await
                .expect("learned reply");
            assert!(
                String::from_utf8(d312_raw_bytes(first).await)
                    .expect("first stream")
                    .contains("pong")
            );
            assert!(
                String::from_utf8(d312_raw_bytes(second).await)
                    .expect("second stream")
                    .contains("pong")
            );
            let calls = server.received_requests().await.expect("requests");
            let paths: Vec<String> = calls
                .iter()
                .map(|call| call.url.path().to_owned())
                .collect();
            assert_eq!(
                paths,
                [
                    format!("/{endpoint_path}"),
                    format!("/v1/{endpoint_path}"),
                    format!("/v1/{endpoint_path}")
                ]
            );
            for call in &calls[1..] {
                let body: serde_json::Value =
                    serde_json::from_slice(&call.body).expect("request JSON");
                assert_eq!(body["stream"], serde_json::json!(false));
            }
        }
    }

    #[tokio::test]
    async fn d312_direct_transport_keeps_messages_status_classification() {
        use hofund_plugin_api::ProtocolId;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": {"message": "This organization has been disabled."}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let root = tempfile::tempdir().expect("state");
        let host = hofund_kit_upstream::runtime_host(
            hofund_plugin_api::PluginId::from_static("d312-status"),
            "test-key",
            root.path(),
            hofund_kit_upstream::HttpLimits::default(),
        )
        .expect("host");
        let mut endpoint = hofund_provider::Endpoint::new("whole", server.uri());
        endpoint.stream_off = true;
        let provider = super::anthropic(endpoint, &host).expect("provider");
        let error = match provider
            .execute(d312_stream_request(), ProtocolId::ANTHROPIC_MESSAGES)
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("status refusal became a completion"),
        };
        assert_eq!(error.status(), Some(403));
        assert!(error.is_ordinary_failure());
    }

    #[tokio::test]
    async fn d312_direct_transport_asks_whole_and_returns_a_raw_stream() {
        use hofund_plugin_api::{Completion, ProtocolId, Request};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": "demo",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "pong"},
                    "finish_reason": "stop"
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let root = tempfile::tempdir().expect("state");
        let host = hofund_kit_upstream::runtime_host(
            hofund_plugin_api::PluginId::from_static("d312"),
            "test-key",
            root.path(),
            hofund_kit_upstream::HttpLimits::default(),
        )
        .expect("host");
        let mut endpoint = hofund_provider::Endpoint::new("whole", format!("{}/v1", server.uri()));
        endpoint.stream_off = true;
        let provider = super::openai_compat(hofund_provider::OpenAiProtocol::Chat, endpoint, &host)
            .expect("provider");
        let mut request = Request::new("demo");
        request.stream = true;
        let completion = provider
            .execute(request, ProtocolId::OPENAI_CHAT)
            .await
            .expect("whole reply");
        let Completion::Raw(mut body) = completion.peel() else {
            panic!("expected raw stream");
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next_chunk().await {
            bytes.extend_from_slice(&chunk.expect("chunk"));
        }
        let text = String::from_utf8(bytes).expect("stream text");
        assert!(text.contains("pong"), "{text}");
        assert!(text.contains("data: [DONE]"), "{text}");
        let seen = server.received_requests().await.expect("request");
        let body: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json");
        assert_eq!(body["stream"], serde_json::json!(false));
        assert_eq!(
            seen[0]
                .headers
                .get("accept")
                .expect("accept")
                .to_str()
                .expect("accept text"),
            "application/json"
        );
    }

    #[tokio::test]
    async fn bridge_forwards_model_list_and_probe_to_the_adapter() {
        use hofund_plugin_api::{ListQuery, ProbeQuery, ProtocolId, UpstreamProvider};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "chat"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let endpoint = hofund_provider::Endpoint::new("test", format!("{}/v1", server.uri()));
        let adapter =
            hofund_provider::OpenAiCompat::new(hofund_provider::OpenAiProtocol::Chat, endpoint)
                .expect("adapter");
        let bridged = super::Bridged {
            inner: std::sync::Arc::new(adapter),
        };
        let listed = bridged.list_models(&ListQuery::new()).await.expect("list");
        assert_eq!(listed.models()[0].id(), "chat");
        let query = ProbeQuery::new(ProtocolId::OPENAI_CHAT, "chat").expect("query");
        bridged.probe(&query).await.expect("probe");
        assert_eq!(server.received_requests().await.expect("requests").len(), 2);
    }
}
