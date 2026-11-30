//! Data the traits pass around. None of these types perform I/O.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use hofund_ir::{ContentPart, Message, Request, Role};

use secrecy::SecretString;

use crate::error::PluginError;
use crate::id::{AccountId, PluginId, PluginKey, PluginKind, ProtocolId, TierId};

/// One account in the store. The secret stays in the store, not on this value.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Account {
    key: PluginKey,
    id: AccountId,
    label: String,
}

impl Account {
    /// An account for `plugin`.
    ///
    /// Plugins use [`AccountsHandle::account`](crate::AccountsHandle::account),
    /// which fills `plugin` from the [`HostContext`](crate::HostContext).
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `label` is empty.
    pub(crate) fn new(
        plugin: PluginKey,
        id: AccountId,
        label: impl Into<String>,
    ) -> Result<Self, PluginError> {
        let label = label.into();
        if label.is_empty() {
            return Err(PluginError::config("account label is empty"));
        }
        Ok(Self {
            key: plugin,
            id,
            label,
        })
    }

    /// Rebuilds a subscription account stored before kinds were explicit.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `label` is empty.
    #[doc(hidden)]
    pub fn from_stored(
        plugin: PluginId,
        id: AccountId,
        label: impl Into<String>,
    ) -> Result<Self, PluginError> {
        Self::from_stored_scoped(PluginKey::new(PluginKind::Subscription, plugin), id, label)
    }

    /// Rebuilds an account with its storage kind.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `label` is empty.
    #[doc(hidden)]
    pub fn from_stored_scoped(
        plugin: PluginKey,
        id: AccountId,
        label: impl Into<String>,
    ) -> Result<Self, PluginError> {
        Self::new(plugin, id, label)
    }

    /// The plugin that owns the account.
    #[must_use]
    pub const fn plugin(&self) -> &PluginId {
        self.key.id()
    }

    /// The kind-qualified plugin identity that owns the account.
    #[must_use]
    pub const fn key(&self) -> &PluginKey {
        &self.key
    }

    /// The account id.
    #[must_use]
    pub fn id(&self) -> &AccountId {
        &self.id
    }

    /// A label safe to show in the UI.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }
}

/// One quota window returned by a poll.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct QuotaWindow {
    name: String,
    used: u64,
    limit: Option<u64>,
    resets_at: Option<SystemTime>,
    blocking: bool,
    aside: Option<()>,
    trial_credits: bool,
    scope_model: Option<String>,
    models: Vec<String>,
    excluded_models: Vec<String>,
    display: String,
    provider_amount: Option<f64>,
    provider_limit: Option<f64>,
    unit: String,
    runs_out_at: Option<SystemTime>,
    runs_out: Option<f64>,
    outlasts: f64,
    window_span: Option<Duration>,
    pool: String,
    /// The vendor refused further use of this window until it resets.
    held: bool,
}

/// Account-level labels and windows from one quota poll.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct QuotaPoll {
    windows: Vec<QuotaWindow>,
    plan: String,
    user: String,
}

impl QuotaPoll {
    /// Windows only, with empty plan and user labels.
    #[must_use]
    pub fn from_windows(windows: Vec<QuotaWindow>) -> Self {
        Self {
            windows,
            ..Self::default()
        }
    }

    /// Quota windows for routing and display.
    #[must_use]
    pub fn windows(&self) -> &[QuotaWindow] {
        &self.windows
    }

    /// Plan title when the vendor reports one.
    #[must_use]
    pub fn plan(&self) -> &str {
        &self.plan
    }

    /// Account label, often an email, when the vendor reports one.
    #[must_use]
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Sets the plan title on the poll result.
    #[must_use]
    pub fn with_plan(mut self, plan: impl Into<String>) -> Self {
        self.plan = plan.into();
        self
    }

    /// Sets the account label on the poll result.
    #[must_use]
    pub fn with_user(mut self, user: impl Into<String>) -> Self {
        self.user = user.into();
        self
    }
}

impl QuotaWindow {
    /// A window named `name`.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `name` is empty or `used` is greater than
    /// `limit`.
    pub fn new(
        name: impl Into<String>,
        used: u64,
        limit: Option<u64>,
        resets_at: Option<SystemTime>,
    ) -> Result<Self, PluginError> {
        let name = name.into();
        if name.is_empty() {
            return Err(PluginError::config("quota window name is empty"));
        }
        if let Some(limit) = limit
            && used > limit
        {
            return Err(PluginError::config("quota used exceeds limit"));
        }
        Ok(Self {
            name,
            used,
            limit,
            resets_at,
            blocking: true,
            aside: None,
            trial_credits: false,
            scope_model: None,
            models: Vec::new(),
            excluded_models: Vec::new(),
            display: String::new(),
            provider_amount: None,
            provider_limit: None,
            unit: String::new(),
            runs_out_at: None,
            runs_out: None,
            outlasts: 0.0,
            window_span: None,
            pool: String::new(),
            held: false,
        })
    }

    /// The vendor refused further use until reset, so a sign-in switch must
    /// not choose this account while the window stands.
    #[must_use]
    pub const fn with_held(mut self, held: bool) -> Self {
        self.held = held;
        self
    }

    /// Whether an exhausted window stops routing to the account. The default is `true`.
    ///
    /// Set `false` for a window the vendor reports but does not enforce, such
    /// as a weekly total shown next to an enforced five-hour window.
    #[must_use]
    pub const fn with_blocking(mut self, blocking: bool) -> Self {
        self.blocking = blocking;
        self
    }

    /// Excludes this display window from routing without changing its card.
    #[must_use]
    pub const fn with_aside(mut self, aside: bool) -> Self {
        self.aside = if aside { Some(()) } else { None };
        self
    }

    /// Marks a remaining trial or bonus credit window, as distinct from bought credit.
    #[must_use]
    pub const fn with_trial_credits(mut self, trial_credits: bool) -> Self {
        self.trial_credits = trial_credits;
        self
    }

    /// Limits the window to one model. Without it the window covers every model.
    #[must_use]
    pub fn with_scope_model(mut self, model: impl Into<String>) -> Self {
        self.scope_model = Some(model.into());
        self
    }

    /// Limits the window to the listed models. An empty list covers every model.
    #[must_use]
    pub fn with_models(mut self, models: Vec<String>) -> Self {
        self.models = models;
        self
    }

    /// Excludes models from an otherwise account-wide window.
    #[must_use]
    pub fn with_excluded_models(mut self, models: Vec<String>) -> Self {
        self.excluded_models = models;
        self
    }

    /// Sets provider display text that is not a percentage or amount.
    #[must_use]
    pub fn with_display(mut self, display: impl Into<String>) -> Self {
        self.display = display.into();
        self
    }

    /// Sets the vendor's own amount, cap, and unit for quota cards.
    #[must_use]
    pub fn with_provider_count(mut self, amount: f64, limit: f64, unit: impl Into<String>) -> Self {
        self.provider_amount = Some(amount);
        self.provider_limit = Some(limit);
        self.unit = unit.into();
        self
    }

    /// Sets when a non-resetting portion lapses and how much is lost then.
    #[must_use]
    pub const fn with_runs_out(mut self, at: Option<SystemTime>, remaining: Option<f64>) -> Self {
        self.runs_out_at = at;
        self.runs_out = remaining;
        self
    }

    /// Sets how much of what remains outlasts the reset, in the provider's unit.
    #[must_use]
    pub fn with_outlasts(mut self, outlasts: f64) -> Self {
        self.outlasts = outlasts.max(0.0);
        self
    }

    /// Sets the known window length for routing and history.
    #[must_use]
    pub const fn with_window_span(mut self, span: Duration) -> Self {
        self.window_span = Some(span);
        self
    }

    /// Sets the shared pool this window draws on.
    #[must_use]
    pub fn with_pool(mut self, pool: impl Into<String>) -> Self {
        self.pool = pool.into();
        self
    }

    /// Amount used in the vendor's unit, when reported.
    #[must_use]
    pub const fn provider_amount(&self) -> Option<f64> {
        self.provider_amount
    }

    /// Cap in the vendor's unit, when reported.
    #[must_use]
    pub const fn provider_limit(&self) -> Option<f64> {
        self.provider_limit
    }

    /// Unit for [`Self::provider_amount`] and [`Self::provider_limit`].
    #[must_use]
    pub fn unit(&self) -> &str {
        &self.unit
    }

    /// When a non-resetting portion ends.
    #[must_use]
    pub const fn runs_out_at(&self) -> Option<SystemTime> {
        self.runs_out_at
    }

    /// How much is lost at [`Self::runs_out_at`].
    #[must_use]
    pub const fn runs_out(&self) -> Option<f64> {
        self.runs_out
    }

    /// How much of what remains outlasts the reset, in the provider's unit.
    #[must_use]
    pub const fn outlasts(&self) -> f64 {
        self.outlasts
    }

    /// Window length, when the vendor reports one.
    #[must_use]
    pub const fn window_span(&self) -> Option<Duration> {
        self.window_span
    }

    /// Shared pool this window draws on, or an empty string when it stands alone.
    #[must_use]
    pub fn pool(&self) -> &str {
        &self.pool
    }

    /// Whether an exhausted window stops routing to the account.
    #[must_use]
    pub const fn blocking(&self) -> bool {
        self.blocking
    }

    /// Whether this display window is excluded from routing.
    #[must_use]
    pub const fn aside(&self) -> bool {
        self.aside.is_some()
    }

    /// Whether this is a remaining trial or bonus credit window.
    #[must_use]
    pub const fn trial_credits(&self) -> bool {
        self.trial_credits
    }

    /// Whether the vendor refused further use until this window resets.
    #[must_use]
    pub const fn held(&self) -> bool {
        self.held
    }

    /// The one model this window covers, when it is not account-wide.
    #[must_use]
    pub fn scope_model(&self) -> Option<&str> {
        self.scope_model.as_deref()
    }

    /// Models this window covers, or an empty list when it is not restricted to a list.
    #[must_use]
    pub fn models(&self) -> &[String] {
        &self.models
    }

    /// Models exempt from this account-wide window.
    #[must_use]
    pub fn excluded_models(&self) -> &[String] {
        &self.excluded_models
    }

    /// Provider display text, empty when the ordinary units should be shown.
    #[must_use]
    pub fn display(&self) -> &str {
        &self.display
    }

    /// Window name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Units already consumed.
    #[must_use]
    pub const fn used(&self) -> u64 {
        self.used
    }

    /// The cap, when the vendor publishes one.
    #[must_use]
    pub const fn limit(&self) -> Option<u64> {
        self.limit
    }

    /// When the window resets, when the vendor says so.
    #[must_use]
    pub const fn resets_at(&self) -> Option<SystemTime> {
        self.resets_at
    }
}

/// Quota and rate-limit facts observed on a call, including a successful response.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct QuotaObservation {
    plugin: PluginId,
    retry_after: Option<Duration>,
    remaining: Option<u64>,
    limit: Option<u64>,
    window_reset: Option<Duration>,
    spending_credits: bool,
    window: Option<String>,
}

impl QuotaObservation {
    /// An observation for `plugin`.
    ///
    /// Plugins use [`ObserveHandle::observation`](crate::ObserveHandle::observation).
    #[must_use]
    pub(crate) fn new(plugin: PluginId) -> Self {
        Self {
            plugin,
            retry_after: None,
            remaining: None,
            limit: None,
            window_reset: None,
            spending_credits: false,
            window: None,
        }
    }

    /// Rebuilds an observation the kernel already accepted.
    #[doc(hidden)]
    #[must_use]
    pub fn from_stored(plugin: PluginId) -> Self {
        Self::new(plugin)
    }

    /// Sets how long the vendor asked the caller to wait before retrying.
    ///
    /// This is a retry hint, not a quota window reset.
    #[must_use]
    pub const fn with_retry_after(mut self, after: Duration) -> Self {
        self.retry_after = Some(after);
        self
    }

    /// Sets the remaining units.
    #[must_use]
    pub const fn with_remaining(mut self, remaining: u64) -> Self {
        self.remaining = Some(remaining);
        self
    }

    /// Sets the total units in the quota window.
    ///
    /// Together with `remaining`, this lets the kernel compute the used share.
    #[must_use]
    pub const fn with_limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Sets how long until the quota window resets.
    ///
    /// A window reset is distinct from an HTTP retry hint.
    #[must_use]
    pub const fn with_window_reset(mut self, after: Duration) -> Self {
        self.window_reset = Some(after);
        self
    }

    /// Sets whether the account continues by spending credits past its allowance.
    #[must_use]
    pub const fn with_spending_credits(mut self, spending: bool) -> Self {
        self.spending_credits = spending;
        self
    }

    /// Sets the window name the vendor used for this observation.
    #[must_use]
    pub fn with_window(mut self, window: impl Into<String>) -> Self {
        self.window = Some(window.into());
        self
    }

    /// The plugin that saw the headers.
    #[must_use]
    pub fn plugin(&self) -> &PluginId {
        &self.plugin
    }

    /// How long the vendor asked the caller to wait before retrying.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    /// Units still available, when the headers said.
    #[must_use]
    pub const fn remaining(&self) -> Option<u64> {
        self.remaining
    }

    /// Total units in the quota window, when known.
    #[must_use]
    pub const fn limit(&self) -> Option<u64> {
        self.limit
    }

    /// How long until the quota window resets, when known.
    #[must_use]
    pub const fn window_reset(&self) -> Option<Duration> {
        self.window_reset
    }

    /// Whether the account continues by spending credits past its allowance.
    #[must_use]
    pub const fn spending_credits(&self) -> bool {
        self.spending_credits
    }

    /// Window name, when the headers named one.
    #[must_use]
    pub fn window(&self) -> Option<&str> {
        self.window.as_deref()
    }
}

/// The authentication headers learned for an Anthropic-wire call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthChoice {
    /// Send both `x-api-key` and `Authorization: Bearer`.
    Both,
    /// Send only `x-api-key`.
    XApiKey,
    /// Send only `Authorization: Bearer`.
    Bearer,
}

/// One model a list call returned.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelSpec {
    id: String,
    display_name: Option<String>,
    context: u64,
    max_output: u64,
    input_modalities: Vec<String>,
    output_modalities: Vec<String>,
    image_input: Option<bool>,
    endpoints: Vec<String>,
    draws: bool,
    films: bool,
    decides: bool,
    efforts: Vec<String>,
    web_search: Option<String>,
    service_tiers: Vec<String>,
    free: Option<bool>,
    input_price: Option<u64>,
    output_price: Option<u64>,
    cache_read_price: Option<u64>,
    rate: Option<u64>,
    rate_was: u64,
    preferred_api: String,
    catalog_entry: Option<String>,
}

impl ModelSpec {
    /// A model with a non-empty id.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `id` is empty.
    pub fn new(id: impl Into<String>, display_name: Option<String>) -> Result<Self, PluginError> {
        let id = id.into();
        if id.is_empty() {
            return Err(PluginError::config("model id is empty"));
        }
        Ok(Self {
            id,
            display_name,
            context: 0,
            max_output: 0,
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            image_input: None,
            endpoints: Vec::new(),
            draws: false,
            films: false,
            decides: false,
            efforts: Vec::new(),
            web_search: None,
            service_tiers: Vec::new(),
            free: None,
            input_price: None,
            output_price: None,
            cache_read_price: None,
            rate: None,
            rate_was: 0,
            preferred_api: String::new(),
            catalog_entry: None,
        })
    }

    /// Sets the positive context-window size. Zero leaves it unknown.
    #[must_use]
    pub fn with_context(mut self, context: u64) -> Self {
        self.context = context;
        self
    }

    /// Sets the positive maximum output size. Zero leaves it unknown.
    #[must_use]
    pub fn with_max_output(mut self, max_output: u64) -> Self {
        self.max_output = max_output;
        self
    }

    /// Sets the catalog's explicit free-model flag.
    #[must_use]
    pub const fn with_free(mut self, free: bool) -> Self {
        self.free = Some(free);
        self
    }

    /// Sets input, output, and cache-read prices in millionths of a dollar
    /// per million tokens.
    #[must_use]
    pub const fn with_prices(mut self, input: u64, output: u64, cache_read: u64) -> Self {
        self.input_price = Some(input);
        self.output_price = Some(output);
        self.cache_read_price = Some(cache_read);
        self
    }

    /// Sets the current and pre-promotion token multipliers in ten-thousandths.
    /// Zero `rate_was` means no promotion is active.
    #[must_use]
    pub const fn with_rate(mut self, rate: u64, rate_was: u64) -> Self {
        self.rate = Some(rate);
        self.rate_was = rate_was;
        self
    }

    /// Sets the input modalities reported by the vendor.
    #[must_use]
    pub fn with_input_modalities(mut self, modalities: Vec<String>) -> Self {
        self.input_modalities = modalities;
        self
    }

    /// Sets the output modalities reported by the vendor.
    #[must_use]
    pub fn with_output_modalities(mut self, modalities: Vec<String>) -> Self {
        self.output_modalities = modalities;
        self
    }

    /// Sets whether image input is supported, or `None` when it is unknown.
    #[must_use]
    pub const fn with_image_input(mut self, image_input: Option<bool>) -> Self {
        self.image_input = image_input;
        self
    }

    /// Sets the endpoint names reported by the vendor.
    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Vec<String>) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Marks whether the model draws images.
    #[must_use]
    pub const fn with_draws(mut self, draws: bool) -> Self {
        self.draws = draws;
        self
    }

    /// Marks whether the model makes films.
    #[must_use]
    pub const fn with_films(mut self, films: bool) -> Self {
        self.films = films;
        self
    }

    /// Marks whether the model is a decision model.
    #[must_use]
    pub const fn with_decides(mut self, decides: bool) -> Self {
        self.decides = decides;
        self
    }

    /// Sets the supported reasoning effort names.
    #[must_use]
    pub fn with_efforts(mut self, efforts: Vec<String>) -> Self {
        self.efforts = efforts;
        self
    }

    /// Sets native web search. Any other value leaves web search unspecified.
    #[must_use]
    pub fn with_web_search(mut self, web_search: impl Into<String>) -> Self {
        let web_search = web_search.into();
        self.web_search = (web_search == "native").then_some(web_search);
        self
    }

    /// Sets the service tiers reported by the vendor.
    #[must_use]
    pub fn with_service_tiers(mut self, service_tiers: Vec<String>) -> Self {
        self.service_tiers = service_tiers;
        self
    }

    /// Sets the API this model is asked on best.
    ///
    /// A path, a codec id, or `chat` / `responses` / `anthropic` is stored as
    /// that short name. Anything else leaves the choice unknown.
    #[must_use]
    pub fn with_preferred_api(mut self, api: impl Into<String>) -> Self {
        crate::preferred_api_name(&api.into())
            .unwrap_or("")
            .clone_into(&mut self.preferred_api);
        self
    }

    /// Sets a coding-agent catalog entry learned with this model.
    ///
    /// An empty string clears it. The text is the JSON object, kept as the
    /// remote wrote it.
    #[must_use]
    pub fn with_catalog_entry(mut self, entry: impl Into<String>) -> Self {
        let entry = entry.into();
        self.catalog_entry = (!entry.is_empty()).then_some(entry);
        self
    }

    /// The model id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// A display name, when the vendor sent one.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// The context-window size, or zero when unknown.
    #[must_use]
    pub const fn context(&self) -> u64 {
        self.context
    }

    /// The maximum output size, or zero when unknown.
    #[must_use]
    pub const fn max_output(&self) -> u64 {
        self.max_output
    }

    /// Input modalities, empty when the vendor omitted them.
    #[must_use]
    pub fn input_modalities(&self) -> &[String] {
        &self.input_modalities
    }

    /// Output modalities, empty when the vendor omitted them.
    #[must_use]
    pub fn output_modalities(&self) -> &[String] {
        &self.output_modalities
    }

    /// Whether image input is supported, or `None` when unknown.
    #[must_use]
    pub const fn image_input(&self) -> Option<bool> {
        self.image_input
    }

    /// Endpoint names, empty when the vendor omitted them.
    #[must_use]
    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }

    /// Whether the model draws images.
    #[must_use]
    pub const fn draws(&self) -> bool {
        self.draws
    }

    /// Whether the model makes films.
    #[must_use]
    pub const fn films(&self) -> bool {
        self.films
    }

    /// Whether the model is a decision model.
    #[must_use]
    pub const fn decides(&self) -> bool {
        self.decides
    }

    /// Supported reasoning effort names.
    #[must_use]
    pub fn efforts(&self) -> &[String] {
        &self.efforts
    }

    /// `native` when native web search was reported.
    #[must_use]
    pub fn web_search(&self) -> Option<&str> {
        self.web_search.as_deref()
    }

    /// Service tiers, empty when the vendor omitted them.
    #[must_use]
    pub fn service_tiers(&self) -> &[String] {
        &self.service_tiers
    }

    /// `chat`, `responses`, or `anthropic` when a list named a preferred API.
    #[must_use]
    pub fn preferred_api(&self) -> Option<&str> {
        crate::preferred_api_name(&self.preferred_api)
    }

    /// A coding-agent catalog entry learned with this model, as a JSON object.
    #[must_use]
    pub fn catalog_entry(&self) -> Option<&str> {
        self.catalog_entry.as_deref()
    }

    /// The catalog's explicit free-model flag, when one was reported.
    #[must_use]
    pub const fn free(&self) -> Option<bool> {
        self.free
    }

    /// Input, output, and cache-read prices, each when known.
    #[must_use]
    pub const fn prices(&self) -> (Option<u64>, Option<u64>, Option<u64>) {
        (self.input_price, self.output_price, self.cache_read_price)
    }

    /// Current token multiplier, when the subscription reports one.
    #[must_use]
    pub fn rate(&self) -> Option<f64> {
        self.rate.map(decimal_rate)
    }

    /// Pre-promotion token multiplier, or zero when no promotion is active.
    #[must_use]
    pub fn rate_was(&self) -> f64 {
        decimal_rate(self.rate_was)
    }

    /// Current and pre-promotion multipliers in ten-thousandths, for lossless storage.
    #[must_use]
    pub const fn rate_parts(&self) -> (Option<u64>, u64) {
        (self.rate, self.rate_was)
    }

    /// Whether a catalog free flag or a known all-zero price makes the model
    /// free. A false flag does not hide an all-zero price, as in the
    /// reference.
    #[must_use]
    pub const fn costs_nothing(&self) -> bool {
        if matches!(self.free, Some(true)) {
            return true;
        }
        matches!(
            (self.input_price, self.output_price, self.cache_read_price),
            (Some(0), Some(0), Some(0))
        )
    }
}

fn decimal_rate(rate: u64) -> f64 {
    f64::from(u32::try_from(rate).unwrap_or(u32::MAX)) / 10_000.0
}

/// A page of models and the facts a host learned while obtaining it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelList {
    models: Vec<ModelSpec>,
    dropped: Vec<String>,
    next: Option<String>,
    kind: crate::ListKind,
    base_model_fallback: bool,
    v1_fallback: bool,
    auth_choice: Option<AuthChoice>,
    source_url: Option<String>,
}

impl ModelList {
    /// A live-list page. `next` is the token for the following page.
    #[must_use]
    pub fn new(models: Vec<ModelSpec>, next: Option<String>) -> Self {
        Self {
            models,
            dropped: Vec::new(),
            next,
            kind: crate::ListKind::Live,
            base_model_fallback: false,
            v1_fallback: false,
            auth_choice: None,
            source_url: None,
        }
    }

    /// Records the list URL that answered, for host-side response deduplication.
    ///
    /// Userinfo and fragments are removed, and any query is replaced by
    /// `<redacted>`, so this value is safe for the derived `Debug` output.
    #[must_use]
    pub fn with_source_url(mut self, url: impl Into<String>) -> Self {
        self.source_url = Some(crate::safe_url(&url.into()));
        self
    }

    /// Records ids removed by the plugin's model classifier.
    #[must_use]
    pub fn with_dropped(mut self, dropped: Vec<String>) -> Self {
        self.dropped = dropped;
        self
    }

    /// Ids removed by the plugin's model classifier.
    #[must_use]
    pub fn dropped(&self) -> &[String] {
        &self.dropped
    }

    /// Sets the kind of result actually returned.
    #[must_use]
    pub const fn with_kind(mut self, kind: crate::ListKind) -> Self {
        self.kind = kind;
        self
    }

    /// Labels an Azure base-model result as `base models`, not deployments.
    #[must_use]
    pub const fn with_base_model_fallback(mut self, fallback: bool) -> Self {
        self.base_model_fallback = fallback;
        self
    }

    /// Marks a list found only at `{base}/v1/models` for an unversioned base.
    #[must_use]
    pub const fn with_v1_fallback(mut self, fallback: bool) -> Self {
        self.v1_fallback = fallback;
        self
    }

    /// Sets the learned Anthropic-wire authentication choice.
    #[must_use]
    pub const fn with_auth_choice(mut self, choice: AuthChoice) -> Self {
        self.auth_choice = Some(choice);
        self
    }

    /// Models on this page.
    #[must_use]
    pub fn models(&self) -> &[ModelSpec] {
        &self.models
    }

    /// The next page token, when there is another page.
    #[must_use]
    pub fn next(&self) -> Option<&str> {
        self.next.as_deref()
    }

    /// The list URL that answered, with any query redacted.
    #[must_use]
    pub fn source_url(&self) -> Option<&str> {
        self.source_url.as_deref()
    }

    /// The kind of result actually returned.
    #[must_use]
    pub const fn kind(&self) -> crate::ListKind {
        self.kind
    }

    /// Whether this is an Azure `base models` fallback, not a deployment list.
    #[must_use]
    pub const fn base_model_fallback(&self) -> bool {
        self.base_model_fallback
    }

    /// Whether only the `/v1/models` candidate of an unversioned base answered.
    #[must_use]
    pub const fn v1_fallback(&self) -> bool {
        self.v1_fallback
    }

    /// The learned Anthropic-wire authentication choice, when one was learned.
    #[must_use]
    pub const fn auth_choice(&self) -> Option<AuthChoice> {
        self.auth_choice
    }
}

/// A page request for [`crate::UpstreamProvider::list_models`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListQuery {
    limit: Option<u32>,
    page: Option<String>,
    auth_choice: Option<AuthChoice>,
}

impl ListQuery {
    /// The first page, with no limit or learned authentication choice.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limit: None,
            page: None,
            auth_choice: None,
        }
    }

    /// Sets the page size.
    #[must_use]
    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Sets the page token from a previous [`ModelList::next`].
    #[must_use]
    pub fn with_page(mut self, page: impl Into<String>) -> Self {
        self.page = Some(page.into());
        self
    }

    /// Sets the learned Anthropic-wire authentication choice.
    #[must_use]
    pub const fn with_auth_choice(mut self, choice: AuthChoice) -> Self {
        self.auth_choice = Some(choice);
        self
    }

    /// The page size, when the caller set one.
    #[must_use]
    pub const fn limit(&self) -> Option<u32> {
        self.limit
    }

    /// The page token, when this is not the first page.
    #[must_use]
    pub fn page(&self) -> Option<&str> {
        self.page.as_deref()
    }

    /// The learned Anthropic-wire authentication choice supplied by the host.
    #[must_use]
    pub const fn auth_choice(&self) -> Option<AuthChoice> {
        self.auth_choice
    }
}

impl Default for ListQuery {
    fn default() -> Self {
        Self::new()
    }
}

/// What `probe` sends. One minimal request for one protocol.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProbeQuery {
    protocol: ProtocolId,
    model: String,
    auth_choice: Option<AuthChoice>,
    extra_body: Option<bytes::Bytes>,
}

impl ProbeQuery {
    /// A probe of `model` on `protocol`.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `model` is empty.
    pub fn new(protocol: ProtocolId, model: impl Into<String>) -> Result<Self, PluginError> {
        let model = model.into();
        if model.is_empty() {
            return Err(PluginError::config("probe model is empty"));
        }
        Ok(Self {
            protocol,
            model,
            auth_choice: None,
            extra_body: None,
        })
    }

    /// The protocol under test.
    #[must_use]
    pub const fn protocol(&self) -> ProtocolId {
        self.protocol
    }

    /// The upstream model id to probe.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Sets the learned Anthropic-wire authentication choice.
    #[must_use]
    pub const fn with_auth_choice(mut self, choice: AuthChoice) -> Self {
        self.auth_choice = Some(choice);
        self
    }

    /// Sets opaque JSON object bytes for the plugin to validate and merge.
    #[must_use]
    pub fn with_extra_body(mut self, body: bytes::Bytes) -> Self {
        self.extra_body = Some(body);
        self
    }

    /// The learned Anthropic-wire authentication choice supplied by the host.
    #[must_use]
    pub const fn auth_choice(&self) -> Option<AuthChoice> {
        self.auth_choice
    }

    /// Opaque extra JSON object bytes, validated by the plugin or SDK merger.
    #[must_use]
    pub fn extra_body(&self) -> Option<&bytes::Bytes> {
        self.extra_body.as_ref()
    }

    /// A unary request with one short user message.
    #[must_use]
    pub fn minimal_request(&self) -> Request {
        let mut request = Request::new(self.model.clone());
        let mut message = Message::new(Role::User);
        message.content.push(ContentPart::text("hi"));
        request.messages.push(message);
        request
    }
}

impl std::fmt::Debug for ProbeQuery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProbeQuery")
            .field("protocol", &self.protocol)
            .field("model", &self.model)
            .field("auth_choice", &self.auth_choice)
            .field("extra_body", &self.extra_body.as_ref().map(|_| "<opaque>"))
            .finish()
    }
}

/// A quota poll.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct QuotaQuery {
    account: Option<AccountId>,
}

impl QuotaQuery {
    /// A quota poll with no account filter.
    #[must_use]
    pub fn new() -> Self {
        Self { account: None }
    }

    /// Restricts the poll to one account.
    #[must_use]
    pub fn for_account(account: AccountId) -> Self {
        Self {
            account: Some(account),
        }
    }

    /// The account filter, when set.
    #[must_use]
    pub fn account(&self) -> Option<&AccountId> {
        self.account.as_ref()
    }
}

impl Default for QuotaQuery {
    fn default() -> Self {
        Self::new()
    }
}

/// A binary name the process spawner resolves. Not a shell command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BinaryName {
    value: &'static str,
}

impl BinaryName {
    /// A single binary name such as `example-agent`.
    ///
    /// # Panics
    ///
    /// Panics when `value` is empty, has a path separator, or contains a shell
    /// metacharacter.
    #[must_use]
    pub const fn new(value: &'static str) -> Self {
        assert!(
            is_binary_name(value),
            "bridge command must be one binary name"
        );
        Self { value }
    }

    /// The binary name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.value
    }
}

const fn is_http_url(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() || byte == b'"' || byte == b'\'' {
            return false;
        }
        index += 1;
    }
    let https = b"https://";
    let http = b"http://";
    starts_with(bytes, https) || starts_with(bytes, http)
}

const fn starts_with(bytes: &[u8], prefix: &[u8]) -> bool {
    if bytes.len() < prefix.len() {
        return false;
    }
    let mut index = 0;
    while index < prefix.len() {
        if bytes[index] != prefix[index] {
            return false;
        }
        index += 1;
    }
    true
}

const fn is_binary_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let ok = byte.is_ascii_alphanumeric()
            || byte == b'-'
            || byte == b'_'
            || byte == b'.'
            || byte == b'+';
        if !ok {
            return false;
        }
        index += 1;
    }
    true
}

/// The kind of sign-in a subscription plugin uses, without per-instance data.
///
/// [`SubscriptionSpec::flow`] reports it statically; the built instance's
/// [`SignInFlow`] must have the same kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignInFlowKind {
    /// Loopback PKCE.
    Pkce,
    /// A device code.
    Device,
    /// A token the user pastes from a file or a command.
    TokenFile,
    /// A vendor binary the spawner resolves.
    Bridge,
}

/// How a subscription instance signs in. Built from validated options.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignInFlow {
    /// Loopback PKCE.
    Pkce,
    /// A device code against a host taken from validated options.
    Device(DeviceFlow),
    /// A token the user pastes from a file or a command.
    TokenFile,
    /// A vendor binary the spawner resolves. Not a shell string.
    Bridge {
        /// The binary name, such as `example-agent`.
        command: BinaryName,
    },
}

impl SignInFlow {
    /// The kind of this flow.
    #[must_use]
    pub const fn kind(&self) -> SignInFlowKind {
        match self {
            Self::Pkce => SignInFlowKind::Pkce,
            Self::Device(_) => SignInFlowKind::Device,
            Self::TokenFile => SignInFlowKind::TokenFile,
            Self::Bridge { .. } => SignInFlowKind::Bridge,
        }
    }
}

/// A device-code flow on one `https` host, such as an enterprise tenant.
///
/// The host is validated and lowercased: `https` only, with no userinfo, port,
/// path, query or fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceFlow {
    host: String,
    path: &'static str,
}

impl DeviceFlow {
    /// A device flow on `host`. `host` is a bare DNS name such as
    /// `tenant.example.com`, or `https://` followed by one, with at most a
    /// trailing `/`.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when the scheme is not `https`, or the text has
    /// userinfo, a port, a path, a query, a fragment, or is not a DNS name.
    pub fn new(host: &str) -> Result<Self, PluginError> {
        let rest = match host.split_once("://") {
            Some((scheme, rest)) => {
                if !scheme.eq_ignore_ascii_case("https") {
                    return Err(PluginError::config("device flow host must use https"));
                }
                rest.strip_suffix('/').unwrap_or(rest)
            }
            None => host,
        };
        if rest.contains('@') {
            return Err(PluginError::config(
                "device flow host must not have userinfo",
            ));
        }
        if rest.contains(':') {
            return Err(PluginError::config("device flow host must not have a port"));
        }
        if rest.contains(['/', '?', '#']) {
            return Err(PluginError::config(
                "device flow host must not have a path, query or fragment",
            ));
        }
        let host = rest.to_ascii_lowercase();
        if !is_dns_name(&host) {
            return Err(PluginError::config("device flow host is not a DNS name"));
        }
        Ok(Self { host, path: "/" })
    }

    /// The same host with a fixed verification path such as `/login/device`.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `path` does not start with `/`, or has a
    /// query, fragment, whitespace, backslash or `..` segment.
    pub fn with_path(mut self, path: &'static str) -> Result<Self, PluginError> {
        let bad = !path.starts_with('/')
            || path.starts_with("//")
            || path.bytes().any(|byte| {
                byte.is_ascii_whitespace()
                    || byte.is_ascii_control()
                    || matches!(byte, b'?' | b'#' | b'\\' | b'@')
            })
            || path.split('/').any(|segment| segment == "..");
        if bad {
            return Err(PluginError::config("device flow path is not a plain path"));
        }
        self.path = path;
        Ok(self)
    }

    /// The validated, lowercased host.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// `https://<host><path>`.
    #[must_use]
    pub fn verification_url(&self) -> String {
        format!("https://{}{}", self.host, self.path)
    }
}

fn is_dns_name(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    })
}

/// What the UI shows while sign-in is in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignInChallenge {
    /// Open this URL.
    OpenUrl {
        /// Absolute URL.
        url: String,
    },
    /// Show a device code.
    DeviceCode {
        /// The code the user enters.
        user_code: String,
        /// Where the user enters it.
        verification_url: String,
    },
    /// Show instructions for a bridge command.
    Instructions {
        /// Text safe to show. It does not include a secret.
        text: String,
    },
}

impl SignInChallenge {
    /// An open-URL challenge.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `url` is not an absolute `http` or `https` URL.
    pub fn open_url(url: impl Into<String>) -> Result<Self, PluginError> {
        let url = url.into();
        if !is_http_url(&url) {
            return Err(PluginError::config(
                "sign-in URL must be absolute http or https",
            ));
        }
        Ok(Self::OpenUrl { url })
    }

    /// A device-code challenge.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when the code is empty or the URL is not absolute.
    pub fn device_code(
        user_code: impl Into<String>,
        verification_url: impl Into<String>,
    ) -> Result<Self, PluginError> {
        let user_code = user_code.into();
        let verification_url = verification_url.into();
        if user_code.is_empty() {
            return Err(PluginError::config("device code is empty"));
        }
        if !is_http_url(&verification_url) {
            return Err(PluginError::config(
                "sign-in URL must be absolute http or https",
            ));
        }
        Ok(Self::DeviceCode {
            user_code,
            verification_url,
        })
    }

    /// Instruction text for a bridge.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `text` is empty.
    pub fn instructions(text: impl Into<String>) -> Result<Self, PluginError> {
        let text = text.into();
        if text.is_empty() {
            return Err(PluginError::config("sign-in instructions are empty"));
        }
        Ok(Self::Instructions { text })
    }
}

/// Input to `start_sign_in` and `complete_sign_in`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignInCtx {
    plugin: PluginId,
    session: String,
    options: BTreeMap<String, String>,
}

/// Hex digits in a sign-in session id: 128 bits.
const SESSION_HEX_LEN: usize = 32;

impl SignInCtx {
    /// A sign-in for `plugin` with an empty session id and no options.
    ///
    /// The kernel builds its contexts with `hofund_plugin_host::sign_in_ctx`,
    /// which sets a fresh session id.
    #[must_use]
    pub fn new(plugin: PluginId) -> Self {
        Self {
            plugin,
            session: String::new(),
            options: BTreeMap::new(),
        }
    }

    /// Sets the session id: 32 lowercase hex digits, 128 bits.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `session` is not 32 lowercase hex digits.
    pub fn with_session(mut self, session: impl Into<String>) -> Result<Self, PluginError> {
        let session = session.into();
        if session.len() != SESSION_HEX_LEN
            || !session
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(PluginError::config(
                "sign-in session id is not 32 lowercase hex digits",
            ));
        }
        self.session = session;
        Ok(self)
    }

    /// Adds one per-sign-in option, such as `host` or `label` from the CLI.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `key` is empty.
    pub fn with_option(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, PluginError> {
        let key = key.into();
        if key.is_empty() {
            return Err(PluginError::config("sign-in option name is empty"));
        }
        self.options.insert(key, value.into());
        Ok(self)
    }

    /// The plugin signing in.
    #[must_use]
    pub fn plugin(&self) -> &PluginId {
        &self.plugin
    }

    /// The session id, the same in `start_sign_in`, `complete_sign_in`, and
    /// `cancel_sign_in` for one sign-in. It is not a secret. It is empty when
    /// the context was not built by the kernel.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    /// One per-sign-in option, when it was given.
    #[must_use]
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }
}

/// Whether a stored account can serve calls. The default is [`AccountStatus::Ready`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccountStatus {
    /// The account can serve calls.
    #[default]
    Ready,
    /// The account must sign in again before it serves calls.
    NeedsSignIn {
        /// Why, without secret material. The UI shows it.
        reason: String,
    },
}

/// Proof the UI collected. Secrets are redacted in [`Debug`].
#[derive(Clone)]
#[non_exhaustive]
pub enum SignInProof {
    /// An OAuth callback.
    Callback {
        /// Authorization code.
        code: SecretString,
        /// The `state` value the helper checked.
        state: String,
        /// OAuth client id returned with the code (Sign in with `ChatGPT`).
        issued_client_id: Option<String>,
    },
    /// A native-app callback carrying an encrypted access token.
    QueryToken {
        /// The provider's user id.
        user_id: String,
        /// The encrypted access token.
        access_token: SecretString,
    },
    /// A device-flow code.
    Device {
        /// The user code.
        user_code: SecretString,
    },
    /// A pasted token.
    Token(SecretString),
    /// Nothing to send: the plugin waits for a flow it started, such as a
    /// loopback callback or a device-code poll.
    Await,
}

impl SignInProof {
    /// A callback proof.
    #[must_use]
    pub fn callback(code: impl Into<SecretString>, state: impl Into<String>) -> Self {
        Self::Callback {
            code: code.into(),
            state: state.into(),
            issued_client_id: None,
        }
    }

    /// A native-app query-token proof.
    #[must_use]
    pub fn query_token(user_id: impl Into<String>, access_token: impl Into<SecretString>) -> Self {
        Self::QueryToken {
            user_id: user_id.into(),
            access_token: access_token.into(),
        }
    }

    /// A device proof.
    #[must_use]
    pub fn device(user_code: impl Into<SecretString>) -> Self {
        Self::Device {
            user_code: user_code.into(),
        }
    }

    /// A pasted token.
    #[must_use]
    pub fn token(token: impl Into<SecretString>) -> Self {
        Self::Token(token.into())
    }
}

impl std::fmt::Debug for SignInProof {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Callback {
                state,
                issued_client_id,
                ..
            } => formatter
                .debug_struct("Callback")
                .field("code", &"<redacted>")
                .field("state", state)
                .field("issued_client_id", issued_client_id)
                .finish(),
            Self::QueryToken { user_id, .. } => formatter
                .debug_struct("QueryToken")
                .field("user_id", user_id)
                .field("access_token", &"<redacted>")
                .finish(),
            Self::Device { .. } => formatter.write_str("Device { user_code: <redacted> }"),
            Self::Token(_) => formatter.write_str("Token(<redacted>)"),
            Self::Await => formatter.write_str("Await"),
        }
    }
}

/// Where a subscription writes the agent's own sign-in, and the names the CLI accepts.
///
/// The daemon reads this from the plugin spec. It does not name a product.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentSignIn {
    names: &'static [&'static str],
    home_env: &'static str,
    home_dir: &'static str,
    sign_in_spends: bool,
}

impl AgentSignIn {
    /// A declaration. `names` are CLI aliases. `home_env` overrides `home_dir`
    /// under `HOME` when the variable is set.
    ///
    /// # Panics
    ///
    /// Panics when `names` is empty or any string is empty.
    #[must_use]
    pub const fn new(
        names: &'static [&'static str],
        home_env: &'static str,
        home_dir: &'static str,
    ) -> Self {
        assert!(!names.is_empty(), "agent sign-in names are empty");
        let mut index = 0;
        while index < names.len() {
            assert!(!names[index].is_empty(), "agent sign-in name is empty");
            index += 1;
        }
        assert!(!home_env.is_empty(), "agent sign-in home env is empty");
        assert!(!home_dir.is_empty(), "agent sign-in home dir is empty");
        Self {
            names,
            home_env,
            home_dir,
            sign_in_spends: false,
        }
    }

    /// The agent's own requests spend the account, so the sign-in stays on the
    /// account it moved to until that one is spent too.
    #[must_use]
    pub const fn with_sign_in_spends(mut self, sign_in_spends: bool) -> Self {
        self.sign_in_spends = sign_in_spends;
        self
    }

    /// CLI names, including short aliases.
    #[must_use]
    pub const fn names(&self) -> &'static [&'static str] {
        self.names
    }

    /// Environment variable that overrides the home directory.
    #[must_use]
    pub const fn home_env(&self) -> &'static str {
        self.home_env
    }

    /// Directory under `HOME` when `home_env` is unset.
    #[must_use]
    pub const fn home_dir(&self) -> &'static str {
        self.home_dir
    }

    /// Whether the sign-in itself spends the allowance.
    #[must_use]
    pub const fn sign_in_spends(&self) -> bool {
        self.sign_in_spends
    }
}

/// One agent sign-in an account-discovery pass found. Holds identity only;
/// secrets stay in the agent's files until an explicit import.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiscoveredAgentAccount {
    id: AccountId,
    label: String,
    reference: String,
}

impl DiscoveredAgentAccount {
    /// Builds a discovery row. `reference` is an opaque handle for
    /// [`Subscription::import_agent_sign_in`](crate::Subscription::import_agent_sign_in).
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when `label` or `reference` is empty.
    pub fn new(
        id: AccountId,
        label: impl Into<String>,
        reference: impl Into<String>,
    ) -> Result<Self, PluginError> {
        let label = label.into();
        let reference = reference.into();
        if label.is_empty() {
            return Err(PluginError::config(
                "a discovered account has an empty label",
            ));
        }
        if reference.is_empty() {
            return Err(PluginError::config(
                "a discovered account has an empty reference",
            ));
        }
        Ok(Self {
            id,
            label,
            reference,
        })
    }

    /// Stable account id.
    #[must_use]
    pub fn id(&self) -> &AccountId {
        &self.id
    }

    /// Human-readable label, such as an email.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Opaque import handle; never holds secret material.
    #[must_use]
    pub fn reference(&self) -> &str {
        &self.reference
    }
}

/// Static metadata for a subscription plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscriptionSpec {
    plugin: PluginId,
    display_name: &'static str,
    flow: SignInFlowKind,
    max_accounts: u64,
    agent_sign_in: Option<AgentSignIn>,
    daily_warmup: bool,
    daily_checkin: bool,
    stale_replica_quota: bool,
}

impl SubscriptionSpec {
    /// A spec. `display_name` must be non-empty. Generated code calls this.
    ///
    /// # Panics
    ///
    /// Panics when `display_name` is empty.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(
        plugin: PluginId,
        display_name: &'static str,
        flow: SignInFlowKind,
    ) -> Self {
        assert!(
            !display_name.is_empty(),
            "subscription display name is empty"
        );
        Self {
            plugin,
            display_name,
            flow,
            max_accounts: 0,
            agent_sign_in: None,
            daily_warmup: false,
            daily_checkin: false,
            stale_replica_quota: false,
        }
    }

    /// Declares that this subscription switches an agent's own sign-in.
    #[must_use]
    pub const fn with_agent_sign_in(mut self, agent_sign_in: AgentSignIn) -> Self {
        self.agent_sign_in = Some(agent_sign_in);
        self
    }

    /// Declares how many accounts may take requests at once. Zero means no
    /// plugin default; values above 1000 are capped.
    #[must_use]
    pub const fn with_max_accounts(mut self, max_accounts: u64) -> Self {
        self.max_accounts = if max_accounts > 1000 {
            1000
        } else {
            max_accounts
        };
        self
    }

    /// Declares that this subscription can run daily warm-up requests.
    #[must_use]
    pub const fn with_daily_warmup(mut self, daily_warmup: bool) -> Self {
        self.daily_warmup = daily_warmup;
        self
    }

    /// Declares that this subscription can run daily check-in requests.
    #[must_use]
    pub const fn with_daily_checkin(mut self, daily_checkin: bool) -> Self {
        self.daily_checkin = daily_checkin;
        self
    }

    /// Declares that replicas can return a quota window already replaced by a reset.
    #[must_use]
    pub const fn with_stale_replica_quota(mut self, stale_replica_quota: bool) -> Self {
        self.stale_replica_quota = stale_replica_quota;
        self
    }

    /// The plugin id.
    #[must_use]
    pub const fn plugin(&self) -> &PluginId {
        &self.plugin
    }

    /// The name the UI shows.
    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        self.display_name
    }

    /// The kind of sign-in every instance uses. The instance's
    /// [`SignInFlow`] carries the per-instance data, such as a device host.
    #[must_use]
    pub const fn flow(&self) -> SignInFlowKind {
        self.flow
    }

    /// How many accounts may take requests at once, or zero for no default.
    #[must_use]
    pub const fn max_accounts(&self) -> u64 {
        self.max_accounts
    }

    /// Agent sign-in switching, when this subscription owns one.
    #[must_use]
    pub const fn agent_sign_in(&self) -> Option<AgentSignIn> {
        self.agent_sign_in
    }

    /// Whether daily warm-up is implemented for this subscription.
    #[must_use]
    pub const fn daily_warmup(&self) -> bool {
        self.daily_warmup
    }

    /// Whether daily check-in is implemented for this subscription.
    #[must_use]
    pub const fn daily_checkin(&self) -> bool {
        self.daily_checkin
    }

    /// Whether quota history rejects a running window's stale predecessors.
    #[must_use]
    pub const fn stale_replica_quota(&self) -> bool {
        self.stale_replica_quota
    }
}

/// A non-empty, lowercase substring a tier slot matches against the model id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MatchNeedle {
    value: &'static str,
}

impl MatchNeedle {
    /// A non-empty lowercase needle such as `example-fable-`.
    ///
    /// Generated descriptions call this while building a [`Slot`].
    ///
    /// # Panics
    ///
    /// Panics when `value` is empty or contains an uppercase ASCII character.
    #[doc(hidden)]
    #[must_use]
    pub const fn new(value: &'static str) -> Self {
        assert!(!value.is_empty(), "model match needle is empty");
        let bytes = value.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            assert!(
                !bytes[index].is_ascii_uppercase(),
                "model match needle must be lowercase"
            );
            index += 1;
        }
        Self { value }
    }

    /// The needle text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.value
    }
}

/// Where an agent description writes one value.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Slot {
    /// The gateway origin, without a trailing `/v1`.
    #[doc(hidden)]
    Origin,
    /// The gateway origin plus `/v1`.
    #[doc(hidden)]
    V1,
    /// The bearer token.
    #[doc(hidden)]
    Token,
    /// A fixed string.
    #[doc(hidden)]
    Literal(&'static str),
    /// Writes a model only when the set key has no non-empty string.
    ///
    /// The value comes from the non-empty string at `from` in the same file,
    /// when present. Otherwise it comes from the only non-empty visible route;
    /// if there is not exactly one, the write is skipped.
    #[doc(hidden)]
    ModelIfUnset {
        /// Another key in the same file from which to take the model.
        from: Option<&'static str>,
    },
    /// Writes the model key to a visible gateway route.
    ///
    /// On connect the value is the only non-empty visible route when there is
    /// exactly one, or the route already at the key when it names a route.
    /// A pick writes the chosen route. With `[model]` and `restore_on_clear`,
    /// clear restores the connect-time value from the backup. The write is
    /// skipped when there is not exactly one visible route and the key does
    /// not already name one.
    #[doc(hidden)]
    ModelRoute,
    /// Text with gateway values filled in, such as `Bearer {token}`.
    ///
    /// `{origin}`, `{v1}`, and `{token}` are replaced with the gateway
    /// origin, the origin followed by `/v1`, and the gateway token; every
    /// other character is written as is. The write is skipped when the agent
    /// does not route through the gateway.
    #[doc(hidden)]
    Template(&'static str),
    /// A value that names hofund beside the model, such as a provider key
    /// read together with the model key.
    ///
    /// `value` is written when the model is set to a route, and when connect
    /// leaves the description's model key, in the same logical file, on a
    /// visible route while this key and every `unless` key in the file have
    /// no non-empty string. When the model is cleared it goes back to the
    /// value the file had before connect, or is dropped when it had none.
    /// While the model key names a route, a token refresh rewrites a value
    /// that holds `{token}`.
    #[doc(hidden)]
    ModelPair {
        /// The text written, with `{origin}`, `{v1}`, and `{token}` filled
        /// in as for [`Slot::Template`].
        value: &'static str,
        /// Keys whose non-empty string means the user picked a provider.
        unless: &'static [&'static str],
        /// When set, `value` is JSON written as a typed value, such as `1`
        /// or a whole object, with the placeholders filled in inside its
        /// strings; any value already at the key then counts as a pick.
        json: bool,
    },
    /// A tier environment variable.
    ///
    /// The value is the non-empty string at the description's model key when
    /// that key is in the same logical file, otherwise the only non-empty
    /// visible route. The write is skipped when neither exists. When
    /// `when_model_matches` is set, the value is written only when it contains
    /// the needle, using ASCII case-insensitive matching.
    #[doc(hidden)]
    ModelTier {
        /// Tier name, such as `fable`.
        tier: TierId,
        /// When set, the write runs only if the model id contains this text.
        when_model_matches: Option<MatchNeedle>,
    },
    /// A JSON object with one entry per distinct non-empty visible model.
    ///
    /// Each entry has the shape `{ "name": "<id>", "variants": {} }`. The
    /// object is written as raw JSON, and this slot is valid only in JSON files.
    #[doc(hidden)]
    CatalogModels,
    /// A fixed JSON value, such as `false`, `3`, or an object.
    ///
    /// The text is written as raw JSON, and this slot is valid only in JSON
    /// and YAML files.
    #[doc(hidden)]
    Json(&'static str),
    /// A fixed JSON value written only while at least one visible model is
    /// listed, such as a flag that is wrong for an empty model list.
    ///
    /// The text is written as raw JSON, and this slot is valid only in JSON
    /// and YAML files. With no visible model the write is skipped and a value
    /// already in the file is left as it is.
    #[doc(hidden)]
    JsonWithModels(&'static str),
    /// A JSON array with one object per distinct non-empty visible model.
    ///
    /// Objects follow route order and hold `fields` in declaration order.
    /// The array is written as raw JSON, and this slot is valid only in JSON
    /// and YAML files.
    #[doc(hidden)]
    ModelArray {
        /// The fields of each model object.
        fields: &'static [ModelField],
    },
    /// hofund's entries in an array the user also writes to.
    ///
    /// An entry is hofund's when it is an object that passes every `owner`
    /// test. Writing drops hofund's entries, keeps the user's in order, and
    /// adds hofund's after them: one object per distinct non-empty visible
    /// model when `each_model` is set, otherwise one object. Disconnect drops
    /// hofund's entries and keeps every other entry, including entries added
    /// after connect. The key `.` names the document root. This slot is valid
    /// only in JSON and YAML files.
    #[doc(hidden)]
    Append {
        /// Tests that all hold for an entry hofund owns.
        owner: &'static [OwnerTest],
        /// One object per model when set, otherwise a single object.
        each_model: bool,
        /// The fields of each object hofund writes.
        fields: &'static [ModelField],
    },
    /// hofund's entries in a map keyed by name: a JSON object, a YAML
    /// mapping, or a TOML table.
    ///
    /// Each distinct non-empty visible model gets one entry, named `prefix`
    /// followed by the model id, holding `fields` in declaration order;
    /// entries follow route order. An entry is hofund's when its name starts
    /// with `prefix`. Writing drops hofund's entries, keeps the user's, and
    /// adds hofund's after them; disconnect drops hofund's entries and keeps
    /// every other entry. An empty `prefix` makes every entry hofund's, so
    /// the map is replaced and disconnect restores what was there before. In
    /// a TOML file each entry is a table and JSON numbers, booleans, arrays,
    /// and objects keep their types. The key `.` names the document root.
    #[doc(hidden)]
    ModelMap {
        /// The start of every entry name hofund writes.
        prefix: &'static str,
        /// The fields of each entry.
        fields: &'static [ModelField],
    },
}

/// One test an array entry passes when hofund owns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerTest {
    key: &'static str,
    text: &'static str,
    prefix: bool,
}

impl OwnerTest {
    /// The entry's string at `key` equals `text`.
    #[doc(hidden)]
    #[must_use]
    pub const fn equals(key: &'static str, text: &'static str) -> Self {
        Self {
            key,
            text,
            prefix: false,
        }
    }

    /// The entry's string at `key` starts with `text`.
    #[doc(hidden)]
    #[must_use]
    pub const fn prefix(key: &'static str, text: &'static str) -> Self {
        Self {
            key,
            text,
            prefix: true,
        }
    }

    /// The entry key the test reads.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The text the entry's string is compared with.
    #[must_use]
    pub const fn text(&self) -> &'static str {
        self.text
    }

    /// Whether the string only has to start with [`Self::text`].
    #[must_use]
    pub const fn is_prefix(&self) -> bool {
        self.prefix
    }

    /// Whether `value`, an entry's string at [`Self::key`], passes.
    #[must_use]
    pub fn matches(&self, value: &str) -> bool {
        if self.prefix {
            value.starts_with(self.text)
        } else {
            value == self.text
        }
    }
}

/// One field of each object a [`Slot::ModelArray`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelField {
    key: &'static str,
    value: ModelValue,
}

impl ModelField {
    /// A field holding the model id.
    #[doc(hidden)]
    #[must_use]
    pub const fn id(key: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Id,
        }
    }

    /// A field holding a fixed string.
    #[doc(hidden)]
    #[must_use]
    pub const fn literal(key: &'static str, text: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Literal(text),
        }
    }

    /// A field holding fixed JSON text.
    #[doc(hidden)]
    #[must_use]
    pub const fn json(key: &'static str, text: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Json(text),
        }
    }

    /// A field holding the gateway origin plus `/v1`.
    #[doc(hidden)]
    #[must_use]
    pub const fn v1(key: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::V1,
        }
    }

    /// A field holding the gateway origin, without `/v1`.
    #[doc(hidden)]
    #[must_use]
    pub const fn origin(key: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Origin,
        }
    }

    /// A field holding the bearer token.
    #[doc(hidden)]
    #[must_use]
    pub const fn token(key: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Token,
        }
    }

    /// A field holding the model id after a fixed prefix.
    #[doc(hidden)]
    #[must_use]
    pub const fn prefixed(key: &'static str, prefix: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Prefixed(prefix),
        }
    }

    /// A field holding text with `{origin}`, `{v1}`, and `{token}` filled
    /// in, as for [`Slot::Template`].
    #[doc(hidden)]
    #[must_use]
    pub const fn template(key: &'static str, text: &'static str) -> Self {
        Self {
            key,
            value: ModelValue::Template(text),
        }
    }

    /// A field holding one object of `fields`, for the same model.
    #[doc(hidden)]
    #[must_use]
    pub const fn object(key: &'static str, fields: &'static [Self]) -> Self {
        Self {
            key,
            value: ModelValue::Object(fields),
        }
    }

    /// A field holding an array with one object of `fields` per model.
    #[doc(hidden)]
    #[must_use]
    pub const fn models(key: &'static str, fields: &'static [Self]) -> Self {
        Self {
            key,
            value: ModelValue::Models(fields),
        }
    }

    /// The object key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The value written under the key.
    #[must_use]
    pub const fn value(&self) -> ModelValue {
        self.value
    }
}

/// What a [`ModelField`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelValue {
    /// The model id.
    Id,
    /// A fixed string.
    Literal(&'static str),
    /// Fixed JSON text.
    Json(&'static str),
    /// The gateway origin plus `/v1`.
    V1,
    /// The gateway origin, without `/v1`.
    Origin,
    /// The bearer token.
    Token,
    /// The model id after a fixed prefix.
    Prefixed(&'static str),
    /// An array with one object of these fields per model.
    Models(&'static [ModelField]),
    /// Text with `{origin}`, `{v1}`, and `{token}` filled in.
    Template(&'static str),
    /// One object of these fields, for the same model.
    Object(&'static [ModelField]),
}

impl ModelValue {
    /// Whether this value, or a nested one, is the bearer token.
    #[must_use]
    pub fn has_token(&self) -> bool {
        match self {
            Self::Token => true,
            Self::Template(text) => text.contains("{token}"),
            Self::Models(fields) | Self::Object(fields) => {
                fields.iter().any(|field| field.value.has_token())
            }
            _ => false,
        }
    }
}

impl Slot {
    /// A model write guarded by an existing value at the destination key.
    #[doc(hidden)]
    #[must_use]
    pub const fn model_if_unset(from: Option<&'static str>) -> Self {
        Self::ModelIfUnset { from }
    }

    /// A model write that always selects a gateway route on connect.
    #[doc(hidden)]
    #[must_use]
    pub const fn model_route() -> Self {
        Self::ModelRoute
    }
}

/// How many models an agent file lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Visible {
    /// Every route.
    All,
    /// Only these model ids.
    Only(&'static [&'static str]),
}

/// Whether the agent talks to the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentRoute {
    /// Write the gateway URL and token.
    Gateway,
    /// Picker only. No base URL.
    None,
}

/// File format a description can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileKind {
    /// TOML.
    Toml,
    /// JSON.
    Json,
    /// A dotenv file containing `KEY=VALUE` assignments.
    Env,
    /// YAML with one document whose root is a mapping.
    Yaml,
}

/// One ordered candidate location for a logical agent file.
///
/// Entries may share an id. The engine picks the first candidate whose path
/// is an existing file, otherwise the first with `create = true`, otherwise
/// the first candidate.
///
/// Path templates use `/` separators and start with `~` as the home segment.
/// They contain no drive letters, `..`, empty segments, or backslashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentFile {
    id: &'static str,
    kind: FileKind,
    linux: &'static str,
    macos: &'static str,
    windows: &'static str,
    env_override: Option<&'static str>,
    create: bool,
    env_replaces: Option<&'static str>,
    env_os: [bool; 3],
}

impl AgentFile {
    /// A managed file. Paths are the template strings, not expanded paths.
    /// Generated code calls this. Files are created by default.
    ///
    /// # Panics
    ///
    /// Panics when `id` is empty or any path is empty.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(
        id: &'static str,
        kind: FileKind,
        linux: &'static str,
        macos: &'static str,
        windows: &'static str,
        env_override: Option<&'static str>,
    ) -> Self {
        assert!(!id.is_empty(), "agent file id is empty");
        assert!(
            !linux.is_empty() && !macos.is_empty() && !windows.is_empty(),
            "agent file path is empty"
        );
        if let Some(key) = env_override {
            assert!(!key.is_empty(), "agent file env override is empty");
        }
        Self {
            id,
            kind,
            linux,
            macos,
            windows,
            env_override,
            create: true,
            env_replaces: None,
            env_os: [true; 3],
        }
    }

    /// Sets whether the engine may create this candidate.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_create(mut self, create: bool) -> Self {
        self.create = create;
        self
    }

    /// Sets the leading path-template prefix replaced by `env_override`.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_env_replaces(mut self, prefix: &'static str) -> Self {
        self.env_replaces = Some(prefix);
        self
    }

    /// Sets the operating systems on which `env_override` is followed, in the
    /// order Linux, macOS, Windows. On the others the variable is ignored and
    /// the OS path template is used as written.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_env_os(mut self, linux: bool, macos: bool, windows: bool) -> Self {
        self.env_os = [linux, macos, windows];
        self
    }

    /// File id inside the description.
    #[must_use]
    pub const fn id(&self) -> &'static str {
        self.id
    }

    /// The file format.
    #[must_use]
    pub const fn kind(&self) -> FileKind {
        self.kind
    }

    /// Linux path template.
    #[must_use]
    pub const fn linux(&self) -> &'static str {
        self.linux
    }

    /// macOS path template.
    #[must_use]
    pub const fn macos(&self) -> &'static str {
        self.macos
    }

    /// Windows path template.
    #[must_use]
    pub const fn windows(&self) -> &'static str {
        self.windows
    }

    /// Environment variable that replaces the path when its value is absolute.
    /// Empty and relative values are treated as unset.
    #[must_use]
    pub const fn env_override(&self) -> Option<&'static str> {
        self.env_override
    }

    /// Whether the engine may create this candidate.
    #[must_use]
    pub const fn create(&self) -> bool {
        self.create
    }

    /// Whether `env_override` is followed on Linux, macOS, and Windows, in
    /// that order. Every OS follows it unless the description says otherwise.
    #[must_use]
    pub const fn env_os(&self) -> [bool; 3] {
        self.env_os
    }

    /// Leading path-template prefix replaced by `env_override`.
    ///
    /// When this is `None`, the prefix is the directory of the selected OS
    /// path template, meaning everything before its final `/`.
    #[must_use]
    pub const fn env_replaces(&self) -> Option<&'static str> {
        self.env_replaces
    }
}

/// An OS-specific path template for detection or status checks.
///
/// Templates start with `~` for paths under the session home, with `/` for
/// absolute Unix paths, or with `%NAME%/` for a Windows environment root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentPath {
    linux: &'static str,
    macos: &'static str,
    windows: &'static str,
}

impl AgentPath {
    /// Path templates for each operating system.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(
        linux: &'static str,
        macos: &'static str,
        windows: &'static str,
    ) -> Self {
        Self {
            linux,
            macos,
            windows,
        }
    }

    /// The template for Linux.
    #[must_use]
    pub const fn linux(&self) -> &'static str {
        self.linux
    }

    /// The template for macOS.
    #[must_use]
    pub const fn macos(&self) -> &'static str {
        self.macos
    }

    /// The template for Windows.
    #[must_use]
    pub const fn windows(&self) -> &'static str {
        self.windows
    }
}

/// A key removed on connect and restored from the connect backup on disconnect
/// or when the user clears a hofund route model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentRemove {
    file: &'static str,
    key: &'static str,
}

impl AgentRemove {
    /// A removed key. Generated code calls this.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(file: &'static str, key: &'static str) -> Self {
        assert!(!file.is_empty(), "remove file is empty");
        assert!(!key.is_empty(), "remove key is empty");
        Self { file, key }
    }

    /// Logical file id.
    #[must_use]
    pub const fn file(&self) -> &'static str {
        self.file
    }

    /// Dotted key removed on connect.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }
}

/// An external setting that prevents the agent from reaching the gateway even
/// when managed files match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentStatusCheck {
    /// An organisation admin file sets a gateway URL.
    AdminGateway {
        /// Admin file location per OS.
        path: AgentPath,
        /// Dotted JSON key holding the gateway root URL.
        url_key: &'static str,
    },
    /// An environment variable overrides the gateway root.
    EnvGatewayUrl {
        /// Environment variable name.
        name: &'static str,
    },
}

/// One key a description writes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentSet {
    file: &'static str,
    key: &'static str,
    slot: Slot,
    /// When `Some(true)`, apply only if the config already has a top-level
    /// `providers` object. When `Some(false)`, apply only when it does not.
    providers_table: Option<bool>,
}

impl AgentSet {
    /// A write of `slot` into `key` of `file`. Generated code calls this.
    ///
    /// # Panics
    ///
    /// Panics when `file` or `key` is empty.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(file: &'static str, key: &'static str, slot: Slot) -> Self {
        assert!(
            !file.is_empty() && !key.is_empty(),
            "agent set file and key are required"
        );
        Self {
            file,
            key,
            slot,
            providers_table: None,
        }
    }

    /// Limits this set to legacy `provider.*` or OpenCode 2 `providers.*` layouts.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_providers_table(mut self, providers_table: Option<bool>) -> Self {
        self.providers_table = providers_table;
        self
    }

    /// The file id this set writes.
    #[must_use]
    pub const fn file(&self) -> &'static str {
        self.file
    }

    /// The key inside that file.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// What value the engine writes.
    #[must_use]
    pub const fn slot(&self) -> &Slot {
        &self.slot
    }

    /// Whether this set targets the legacy `provider` table or the v2 `providers` table.
    #[must_use]
    pub const fn providers_table(&self) -> Option<bool> {
        self.providers_table
    }
}

/// Compiled agent metadata. The engine reads this. The API does not plan edits.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentDescription {
    id: PluginId,
    display_name: &'static str,
    binary: &'static str,
    files: &'static [AgentFile],
    sets: &'static [AgentSet],
    model_key: Option<&'static str>,
    model_file: Option<&'static str>,
    model_prefix: Option<&'static str>,
    restore_model_on_clear: bool,
    model_table: Option<&'static str>,
    effort_key: Option<&'static str>,
    effort_file: Option<&'static str>,
    visible: Visible,
    route: AgentRoute,
    requires: &'static [crate::id::SurfaceId],
    credential: Option<AgentCredential>,
    active_provider: Option<AgentActiveProvider>,
    binary_not_go: bool,
    /// Header whose value is the calling agent's id.
    request_agent_header: Option<&'static str>,
    /// User-Agent and `originator` product prefixes that name this agent.
    client_prefixes: &'static [&'static str],
    /// Headers that name this agent even when the user agent names another.
    nested_turn_headers: &'static [&'static str],
    /// Extra client session header names appended after the kernel list.
    session_headers: &'static [&'static str],
    detect_paths: &'static [AgentPath],
    remove: &'static [AgentRemove],
    status_checks: &'static [AgentStatusCheck],
}

/// An agent that names the provider it uses in one key and keeps each
/// provider's model in an entry of a providers map, with an older layout of
/// two flat keys.
///
/// A pick on a file that has `key` or the map holding `entry` sets `key` to
/// `value`, writes the model under `entry`, and removes the flat keys. A file
/// with neither gets `legacy_provider = value` and `legacy_model = model`. The
/// model the agent uses is read under the provider `key` names, else
/// `legacy_provider`, and is hofund's only when that provider is `value`.
/// Clearing removes `key`, both flat keys and `entry`, and keeps other
/// providers' entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentActiveProvider {
    key: &'static str,
    value: &'static str,
    entry: &'static str,
    legacy_provider: &'static str,
    legacy_model: &'static str,
}

impl AgentActiveProvider {
    /// An active-provider layout. Generated code calls this.
    ///
    /// # Panics
    ///
    /// Panics when a field is empty or `entry` has no parent map.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(
        key: &'static str,
        value: &'static str,
        entry: &'static str,
        legacy_provider: &'static str,
        legacy_model: &'static str,
    ) -> Self {
        assert!(!key.is_empty(), "active provider key is empty");
        assert!(!value.is_empty(), "active provider value is empty");
        assert!(!entry.is_empty(), "active provider entry is empty");
        assert!(
            !legacy_provider.is_empty(),
            "active provider legacy_provider is empty"
        );
        assert!(
            !legacy_model.is_empty(),
            "active provider legacy_model is empty"
        );
        Self {
            key,
            value,
            entry,
            legacy_provider,
            legacy_model,
        }
    }

    /// Key naming the provider the agent uses.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// Provider name that is hofund.
    #[must_use]
    pub const fn value(&self) -> &'static str {
        self.value
    }

    /// Dotted path of hofund's entry in the providers map.
    #[must_use]
    pub const fn entry(&self) -> &'static str {
        self.entry
    }

    /// Flat key naming the provider in the older layout.
    #[must_use]
    pub const fn legacy_provider(&self) -> &'static str {
        self.legacy_provider
    }

    /// Flat key holding the model in the older layout.
    #[must_use]
    pub const fn legacy_model(&self) -> &'static str {
        self.legacy_model
    }
}

/// Where an agent reads hofund's key from the OS credential store instead of
/// a file.
///
/// `url` and `windows_target` are templates over `{origin}` and `{v1}`; they
/// never hold the token. `file` names the managed file the item belongs to:
/// the engine keeps its record of what it stored beside that file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgentCredential {
    file: &'static str,
    url: &'static str,
    account: &'static str,
    label: &'static str,
    windows_target: &'static str,
}

impl AgentCredential {
    /// A credential. Generated code calls this.
    ///
    /// # Panics
    ///
    /// Panics when a field is empty or a template names `{token}`.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_static(
        file: &'static str,
        url: &'static str,
        account: &'static str,
        label: &'static str,
        windows_target: &'static str,
    ) -> Self {
        assert!(!file.is_empty(), "credential file is empty");
        assert!(!url.is_empty(), "credential url is empty");
        assert!(!account.is_empty(), "credential account is empty");
        assert!(!label.is_empty(), "credential label is empty");
        assert!(
            !windows_target.is_empty(),
            "credential windows_target is empty"
        );
        assert!(!names_token(url), "credential url names the token");
        assert!(
            !names_token(windows_target),
            "credential windows_target names the token"
        );
        Self {
            file,
            url,
            account,
            label,
            windows_target,
        }
    }

    /// The managed file this item belongs to.
    #[must_use]
    pub const fn file(&self) -> &'static str {
        self.file
    }

    /// Template of the URL the agent looks the key up by.
    #[must_use]
    pub const fn url(&self) -> &'static str {
        self.url
    }

    /// Account (user name) of the item.
    #[must_use]
    pub const fn account(&self) -> &'static str {
        self.account
    }

    /// Label shown by the store, where it has one.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        self.label
    }

    /// Template of the generic-credential target name on Windows.
    #[must_use]
    pub const fn windows_target(&self) -> &'static str {
        self.windows_target
    }
}

const fn names_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = b"{token}";
    let mut start = 0;
    while start + needle.len() <= bytes.len() {
        let mut index = 0;
        while index < needle.len() && bytes[start + index] == needle[index] {
            index += 1;
        }
        if index == needle.len() {
            return true;
        }
        start += 1;
    }
    false
}

impl AgentDescription {
    /// A description. Generated code calls this. It does not use a struct literal.
    ///
    /// # Panics
    ///
    /// Panics when the display name or binary is empty, or a key option is empty.
    #[doc(hidden)]
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub const fn from_static(
        id: PluginId,
        display_name: &'static str,
        binary: &'static str,
        files: &'static [AgentFile],
        sets: &'static [AgentSet],
        model_key: Option<&'static str>,
        effort_key: Option<&'static str>,
        visible: Visible,
        route: AgentRoute,
        requires: &'static [crate::id::SurfaceId],
    ) -> Self {
        assert!(!display_name.is_empty(), "agent display name is empty");
        assert!(
            is_binary_name(binary),
            "agent binary must be one binary name"
        );
        if let Some(key) = model_key {
            assert!(!key.is_empty(), "model key is empty");
        }
        if let Some(key) = effort_key {
            assert!(!key.is_empty(), "effort key is empty");
        }
        Self {
            id,
            display_name,
            binary,
            files,
            sets,
            model_key,
            model_file: None,
            model_prefix: None,
            restore_model_on_clear: false,
            model_table: None,
            effort_key,
            effort_file: None,
            visible,
            route,
            requires,
            credential: None,
            active_provider: None,
            binary_not_go: false,
            request_agent_header: None,
            client_prefixes: &[],
            nested_turn_headers: &[],
            session_headers: &[],
            detect_paths: &[],
            remove: &[],
            status_checks: &[],
        }
    }

    /// Extra paths whose presence means the agent is installed.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_detect_paths(mut self, paths: &'static [AgentPath]) -> Self {
        self.detect_paths = paths;
        self
    }

    /// Keys dropped on connect and restored from the connect backup later.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_remove(mut self, remove: &'static [AgentRemove]) -> Self {
        self.remove = remove;
        self
    }

    /// External overrides reported through status as not connected.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_status_checks(mut self, checks: &'static [AgentStatusCheck]) -> Self {
        self.status_checks = checks;
        self
    }

    /// Header whose value is the calling agent's id.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_request_agent_header(mut self, header: &'static str) -> Self {
        assert!(!header.is_empty(), "request agent header is empty");
        assert!(
            header_token(header),
            "request agent header must be one token"
        );
        self.request_agent_header = Some(header);
        self
    }

    /// Product prefixes matched against the User-Agent and `originator`.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_client_prefixes(mut self, prefixes: &'static [&'static str]) -> Self {
        assert_tokens(prefixes);
        self.client_prefixes = prefixes;
        self
    }

    /// Headers that select this agent even when another agent's product is named.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_nested_turn_headers(mut self, headers: &'static [&'static str]) -> Self {
        assert_tokens(headers);
        self.nested_turn_headers = headers;
        self
    }

    /// Extra session header names merged after the kernel list on the gateway.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_session_headers(mut self, headers: &'static [&'static str]) -> Self {
        assert_tokens(headers);
        self.session_headers = headers;
        self
    }

    /// Keeps the model in an active-provider layout, as `layout` says.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_active_provider(mut self, layout: AgentActiveProvider) -> Self {
        self.active_provider = Some(layout);
        self
    }

    /// Treats a Go program of the agent's binary name as another tool.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_binary_not_go(mut self) -> Self {
        self.binary_not_go = true;
        self
    }

    /// Stores hofund's key in the OS credential store, as `credential` says.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_credential(mut self, credential: AgentCredential) -> Self {
        self.credential = Some(credential);
        self
    }

    /// Sets the logical file containing the model key.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_model_file(mut self, file: &'static str) -> Self {
        assert!(!file.is_empty(), "model file is empty");
        self.model_file = Some(file);
        self
    }

    /// Sets the prefix the agent uses for gateway route names.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_model_prefix(mut self, prefix: &'static str) -> Self {
        assert!(!prefix.is_empty(), "model prefix is empty");
        self.model_prefix = Some(prefix);
        self
    }

    /// Restores the pre-connect model value when the model is cleared.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_model_restore_on_clear(mut self, restore: bool) -> Self {
        self.restore_model_on_clear = restore;
        self
    }

    /// Sets the table whose entries a gateway model value must name.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_model_table(mut self, table: &'static str) -> Self {
        assert!(!table.is_empty(), "model table is empty");
        self.model_table = Some(table);
        self
    }

    /// Sets the logical file containing the effort key.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_effort_file(mut self, file: &'static str) -> Self {
        assert!(!file.is_empty(), "effort file is empty");
        self.effort_file = Some(file);
        self
    }

    /// Plugin id.
    #[must_use]
    pub const fn id(&self) -> &PluginId {
        &self.id
    }

    /// Name the CLI prints.
    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        self.display_name
    }

    /// Binary the engine looks for on `PATH`.
    #[must_use]
    pub const fn binary(&self) -> &'static str {
        self.binary
    }

    /// Managed files.
    #[must_use]
    pub const fn files(&self) -> &'static [AgentFile] {
        self.files
    }

    /// Key writes.
    #[must_use]
    pub const fn sets(&self) -> &'static [AgentSet] {
        self.sets
    }

    /// Optional model key.
    #[must_use]
    pub const fn model_key(&self) -> Option<&'static str> {
        self.model_key
    }

    /// Logical file containing the model key, when explicitly assigned.
    #[must_use]
    pub const fn model_file(&self) -> Option<&'static str> {
        self.model_file
    }

    /// Prefix the agent uses for gateway route names.
    #[must_use]
    pub const fn model_prefix(&self) -> Option<&'static str> {
        self.model_prefix
    }

    /// Whether clearing the model restores its pre-connect value.
    #[must_use]
    pub const fn restore_model_on_clear(&self) -> bool {
        self.restore_model_on_clear
    }

    /// Table whose entries a gateway model value must name.
    #[must_use]
    pub const fn model_table(&self) -> Option<&'static str> {
        self.model_table
    }

    /// Optional effort key.
    #[must_use]
    pub const fn effort_key(&self) -> Option<&'static str> {
        self.effort_key
    }

    /// Logical file containing the effort key, when explicitly assigned.
    #[must_use]
    pub const fn effort_file(&self) -> Option<&'static str> {
        self.effort_file
    }

    /// Which models the file lists.
    #[must_use]
    pub const fn visible(&self) -> Visible {
        self.visible
    }

    /// Whether the agent receives the gateway URL.
    #[must_use]
    pub const fn route(&self) -> AgentRoute {
        self.route
    }

    /// Inbound surfaces this agent needs. The registry checks each id.
    #[must_use]
    pub const fn requires(&self) -> &'static [crate::id::SurfaceId] {
        self.requires
    }

    /// The OS credential store item holding hofund's key, if any.
    #[must_use]
    pub const fn credential(&self) -> Option<&AgentCredential> {
        self.credential.as_ref()
    }

    /// The active-provider layout the model is kept in, if any.
    #[must_use]
    pub const fn active_provider(&self) -> Option<&AgentActiveProvider> {
        self.active_provider.as_ref()
    }

    /// Whether a Go program on `PATH` with the agent's binary name is another
    /// tool rather than the agent.
    #[must_use]
    pub const fn binary_not_go(&self) -> bool {
        self.binary_not_go
    }

    /// Header whose value names the calling agent, when this agent declares one.
    #[must_use]
    pub const fn request_agent_header(&self) -> Option<&'static str> {
        self.request_agent_header
    }

    /// Product prefixes matched against the User-Agent and `originator`.
    #[must_use]
    pub const fn client_prefixes(&self) -> &'static [&'static str] {
        self.client_prefixes
    }

    /// Headers that select this agent even when the user agent names another.
    #[must_use]
    pub const fn nested_turn_headers(&self) -> &'static [&'static str] {
        self.nested_turn_headers
    }

    /// Extra session header names appended after the kernel list on the gateway.
    #[must_use]
    pub const fn session_headers(&self) -> &'static [&'static str] {
        self.session_headers
    }

    /// Extra install-detection paths.
    #[must_use]
    pub const fn detect_paths(&self) -> &'static [AgentPath] {
        self.detect_paths
    }

    /// Keys removed on connect.
    #[must_use]
    pub const fn remove(&self) -> &'static [AgentRemove] {
        self.remove
    }

    /// External gateway overrides checked by status.
    #[must_use]
    pub const fn status_checks(&self) -> &'static [AgentStatusCheck] {
        self.status_checks
    }
}

const fn header_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() || byte == b',' {
            return false;
        }
        index += 1;
    }
    true
}

const fn assert_tokens(values: &[&str]) {
    let mut index = 0;
    while index < values.len() {
        assert!(header_token(values[index]), "empty or spaced token");
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        Account, AccountStatus, AuthChoice, BinaryName, DeviceFlow, ListQuery, MatchNeedle,
        ModelList, ModelSpec, ProbeQuery, QuotaObservation, QuotaWindow, SignInChallenge,
        SignInCtx, SignInFlow, SignInFlowKind, SignInProof,
    };
    use crate::ListKind;
    use crate::id::{AccountId, PluginId, ProtocolId};

    #[test]
    fn credential_templates_never_name_the_token() {
        let spec = super::AgentCredential::from_static("f", "{v1}", "Bearer", "label", "t:{v1}");
        assert_eq!(
            (
                spec.file(),
                spec.url(),
                spec.account(),
                spec.label(),
                spec.windows_target()
            ),
            ("f", "{v1}", "Bearer", "label", "t:{v1}")
        );
        assert!(super::names_token("{token}"));
        assert!(super::names_token("a{token}b"));
        assert!(!super::names_token("{toke}"));
        assert!(!super::names_token("{tokenx"));
        assert!(!super::names_token(""));
        for fields in [
            ["", "{v1}", "a", "l", "t"],
            ["f", "", "a", "l", "t"],
            ["f", "{v1}", "", "l", "t"],
            ["f", "{v1}", "a", "", "t"],
            ["f", "{v1}", "a", "l", ""],
            ["f", "{v1}/{token}", "a", "l", "t"],
            ["f", "{v1}", "a", "l", "t={token}"],
        ] {
            let built = std::panic::catch_unwind(|| {
                super::AgentCredential::from_static(
                    fields[0], fields[1], fields[2], fields[3], fields[4],
                )
            });
            assert!(built.is_err(), "{fields:?}");
        }
    }

    #[test]
    fn model_metadata_round_trips_and_unknown_values_stay_empty() {
        let model = ModelSpec::new("model", Some("Model".to_owned()))
            .expect("model")
            .with_context(32_000)
            .with_max_output(4096)
            .with_input_modalities(vec!["text".to_owned(), "image".to_owned()])
            .with_output_modalities(vec!["text".to_owned()])
            .with_image_input(Some(true))
            .with_endpoints(vec!["chat".to_owned()])
            .with_draws(true)
            .with_films(true)
            .with_decides(true)
            .with_efforts(vec!["low".to_owned(), "high".to_owned()])
            .with_web_search("native")
            .with_service_tiers(vec!["default".to_owned()])
            .with_prices(0, 0, 0);
        assert_eq!(model.context(), 32_000);
        assert_eq!(model.max_output(), 4096);
        assert_eq!(model.input_modalities(), ["text", "image"]);
        assert_eq!(model.output_modalities(), ["text"]);
        assert_eq!(model.image_input(), Some(true));
        assert_eq!(model.endpoints(), ["chat"]);
        assert!(model.draws());
        assert!(model.films());
        assert!(model.decides());
        assert_eq!(model.efforts(), ["low", "high"]);
        assert_eq!(model.web_search(), Some("native"));
        assert_eq!(model.service_tiers(), ["default"]);
        assert_eq!(model.preferred_api(), None);
        assert_eq!(model.catalog_entry(), None);
        assert_eq!(model.free(), None);
        assert_eq!(model.prices(), (Some(0), Some(0), Some(0)));
        assert!(model.costs_nothing());

        let unknown = ModelSpec::new("model", None)
            .expect("model")
            .with_context(0)
            .with_max_output(0)
            .with_web_search("unsupported")
            .with_prices(0, 1, 0)
            .with_free(false);
        assert_eq!(unknown.context(), 0);
        assert_eq!(unknown.max_output(), 0);
        assert_eq!(unknown.image_input(), None);
        assert_eq!(unknown.web_search(), None);
        assert_eq!(unknown.free(), Some(false));
        assert!(!unknown.costs_nothing());
    }

    #[test]
    fn a7_free_flag_alone_or_zero_prices_make_a_model_free() {
        let flagged = ModelSpec::new("flagged", None)
            .expect("model")
            .with_free(true);
        assert!(flagged.costs_nothing());
        let flagged_priced = ModelSpec::new("flagged", None)
            .expect("model")
            .with_prices(1, 1, 1)
            .with_free(true);
        assert!(flagged_priced.costs_nothing());
        let zero = ModelSpec::new("zero", None)
            .expect("model")
            .with_prices(0, 0, 0)
            .with_free(false);
        assert!(zero.costs_nothing());
        assert!(!ModelSpec::new("bare", None).expect("model").costs_nothing());
    }

    #[test]
    fn list_result_labels_and_learned_auth_round_trip() {
        let list = ModelList::new(Vec::new(), None)
            .with_kind(ListKind::Deployments)
            .with_base_model_fallback(true)
            .with_v1_fallback(true)
            .with_auth_choice(AuthChoice::XApiKey);
        assert_eq!(list.kind(), ListKind::Deployments);
        assert!(list.base_model_fallback());
        assert!(list.v1_fallback());
        assert_eq!(list.auth_choice(), Some(AuthChoice::XApiKey));

        let query = ListQuery::new().with_auth_choice(AuthChoice::Bearer);
        assert_eq!(query.auth_choice(), Some(AuthChoice::Bearer));
    }

    #[test]
    fn probe_carries_learned_auth_and_redacts_extra_body() {
        let query = ProbeQuery::new(ProtocolId::ANTHROPIC_MESSAGES, "claude-test")
            .expect("query")
            .with_auth_choice(AuthChoice::XApiKey)
            .with_extra_body(bytes::Bytes::from_static(br#"{"key":"SECRET-BODY"}"#));
        assert_eq!(query.auth_choice(), Some(AuthChoice::XApiKey));
        assert_eq!(
            query.extra_body().map(bytes::Bytes::as_ref),
            Some(&br#"{"key":"SECRET-BODY"}"#[..])
        );
        let debug = format!("{query:?}");
        assert!(!debug.contains("SECRET-BODY"));
        assert!(debug.contains("<opaque>"));
    }

    #[test]
    fn account_label_and_quota_limit_are_checked() {
        assert!(
            Account::from_stored(
                PluginId::from_static("example-agent"),
                AccountId::from_static("work"),
                ""
            )
            .is_err()
        );
        assert!(QuotaWindow::new("five-hour", 3, Some(2), None).is_err());
        assert!(ModelSpec::new("", None).is_err());
    }

    #[test]
    fn quota_observation_separates_retry_reset_usage_and_credits() {
        let observation = QuotaObservation::from_stored(PluginId::from_static("example-agent"))
            .with_retry_after(Duration::from_secs(30))
            .with_remaining(2)
            .with_limit(100)
            .with_window_reset(Duration::from_secs(3_600))
            .with_spending_credits(true);
        assert_eq!(observation.retry_after(), Some(Duration::from_secs(30)));
        assert_eq!(observation.remaining(), Some(2));
        assert_eq!(observation.limit(), Some(100));
        assert_eq!(observation.window_reset(), Some(Duration::from_secs(3_600)));
        assert!(observation.spending_credits());

        let empty = QuotaObservation::from_stored(PluginId::from_static("example-agent"));
        assert_eq!(empty.retry_after(), None);
        assert_eq!(empty.remaining(), None);
        assert_eq!(empty.limit(), None);
        assert_eq!(empty.window_reset(), None);
        assert!(!empty.spending_credits());
    }

    #[test]
    fn probe_request_is_one_short_user_message() {
        let query = ProbeQuery::new(ProtocolId::OPENAI_CHAT, "gpt-test").expect("query");
        let request = query.minimal_request();
        assert_eq!(request.model, "gpt-test");
        assert!(!request.stream);
        assert_eq!(request.messages.len(), 1);
    }

    #[test]
    #[should_panic(expected = "model match needle must be lowercase")]
    fn model_match_needle_rejects_uppercase() {
        let _ = MatchNeedle::new("Example-");
    }

    #[test]
    fn sign_in_urls_and_bridge_names_reject_shell_text() {
        assert!(SignInChallenge::open_url("javascript:alert(1)").is_err());
        assert!(SignInChallenge::device_code("", "https://example.com").is_err());
        let _binary = BinaryName::new("example-agent");
    }

    #[test]
    fn device_flow_rejects_http_userinfo_port_path_query() {
        for (bad, reason) in [
            ("http://tenant.example.com", "https"),
            ("ftp://tenant.example.com", "https"),
            ("https://user@tenant.example.com", "userinfo"),
            ("user:pass@tenant.example.com", "userinfo"),
            ("https://tenant.example.com:8443", "port"),
            ("tenant.example.com:443", "port"),
            ("https://[::1]", "port"),
            ("https://tenant.example.com/login", "path"),
            ("tenant.example.com/", "path"),
            ("https://tenant.example.com?x=1", "query"),
            ("https://tenant.example.com#frag", "fragment"),
            ("", "DNS name"),
            ("https://", "DNS name"),
            ("tenant..example.com", "DNS name"),
            ("-tenant.example.com", "DNS name"),
            ("tenant-.example.com", "DNS name"),
            ("tenant example.com", "DNS name"),
            ("tenant_example.com", "DNS name"),
        ] {
            let error = DeviceFlow::new(bad).expect_err(bad);
            assert!(
                error.to_string().contains(reason),
                "{bad:?}: {error} lacks {reason:?}"
            );
        }
    }

    #[test]
    fn enterprise_host_round_trips() {
        for text in [
            "Tenant.Example.COM",
            "https://Tenant.Example.COM",
            "HTTPS://tenant.example.com/",
        ] {
            let flow = DeviceFlow::new(text).expect(text);
            assert_eq!(flow.host(), "tenant.example.com");
            assert_eq!(flow.verification_url(), "https://tenant.example.com/");
            let again = DeviceFlow::new(flow.host()).expect("round trip");
            assert_eq!(again, flow);
        }
        let flow = DeviceFlow::new("tenant.example.com")
            .and_then(|flow| flow.with_path("/login/device"))
            .expect("path");
        assert_eq!(
            flow.verification_url(),
            "https://tenant.example.com/login/device"
        );
        let long_label = "a".repeat(64);
        assert!(DeviceFlow::new(&format!("{long_label}.example.com")).is_err());
        assert!(DeviceFlow::new(&"a.".repeat(127)).is_err());
    }

    #[test]
    fn device_flow_path_is_plain() {
        let flow = DeviceFlow::new("tenant.example.com").expect("host");
        for bad in [
            "login",
            "//evil.example.com/x",
            "/a?b",
            "/a#b",
            "/a b",
            "/a\\b",
            "/a/../b",
            "/@evil",
        ] {
            assert!(flow.clone().with_path(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn sign_in_flow_kind_follows_the_variant() {
        let device = SignInFlow::Device(DeviceFlow::new("example.com").expect("host"));
        assert_eq!(device.kind(), SignInFlowKind::Device);
        assert_eq!(SignInFlow::Pkce.kind(), SignInFlowKind::Pkce);
        assert_eq!(SignInFlow::TokenFile.kind(), SignInFlowKind::TokenFile);
        let bridge = SignInFlow::Bridge {
            command: BinaryName::new("example-agent"),
        };
        assert_eq!(bridge.kind(), SignInFlowKind::Bridge);
    }

    #[test]
    fn quota_windows_block_by_default_and_cover_every_model() {
        let window = QuotaWindow::new("weekly", 1, Some(10), None).expect("window");
        assert!(window.blocking());
        assert_eq!(window.scope_model(), None);
        assert_eq!(window.models(), &[] as &[String]);
        assert_eq!(window.excluded_models(), &[] as &[String]);
        assert_eq!(window.display(), "");
        let window = window
            .with_blocking(false)
            .with_scope_model("model-a")
            .with_models(vec!["model-a".to_owned()])
            .with_excluded_models(vec!["model-b".to_owned()])
            .with_display("$1.25");
        assert!(!window.blocking());
        assert_eq!(window.scope_model(), Some("model-a"));
        assert_eq!(window.models(), ["model-a"]);
        assert_eq!(window.excluded_models(), ["model-b"]);
        assert_eq!(window.display(), "$1.25");
    }

    #[test]
    fn d255_trial_credit_window_mark_defaults_off() {
        let window = QuotaWindow::new("credits", 1, Some(10), None).expect("window");
        assert!(!window.trial_credits());
        assert!(window.with_trial_credits(true).trial_credits());
    }

    #[test]
    fn account_status_defaults_to_ready() {
        assert_eq!(AccountStatus::default(), AccountStatus::Ready);
        let needs = AccountStatus::NeedsSignIn {
            reason: "token revoked".to_owned(),
        };
        assert_ne!(needs, AccountStatus::Ready);
    }

    #[test]
    fn sign_in_session_must_be_32_lowercase_hex_digits() {
        let plugin = PluginId::from_static("example-agent");
        assert_eq!(SignInCtx::new(plugin.clone()).session(), "");
        let good = "0123456789abcdef0123456789abcdef";
        let ctx = SignInCtx::new(plugin.clone())
            .with_session(good)
            .expect("valid");
        assert_eq!(ctx.session(), good);
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789abcdef",
            "0123456789abcdeg0123456789abcdef",
        ] {
            assert!(
                SignInCtx::new(plugin.clone()).with_session(bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn sign_in_options_need_a_name() {
        let plugin = PluginId::from_static("example-agent");
        let ctx = SignInCtx::new(plugin.clone())
            .with_option("host", "example.test")
            .expect("option");
        assert_eq!(ctx.option("host"), Some("example.test"));
        assert_eq!(ctx.option("label"), None);
        assert!(SignInCtx::new(plugin).with_option("", "x").is_err());
        assert_eq!(format!("{:?}", SignInProof::Await), "Await");
        let proof = SignInProof::query_token("user-1", "ciphertext-secret");
        let shown = format!("{proof:?}");
        assert!(shown.contains("user-1"));
        assert!(!shown.contains("ciphertext-secret"));
    }
}
