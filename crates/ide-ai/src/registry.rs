//! Configured AI providers, their models and per-purpose routing.
//!
//! The registry is built from global user settings only. It never contacts
//! a provider: clients are created on first dispatch and dropped when the
//! configuration changes. A purpose without a route is not configured;
//! nothing falls back to another provider or model.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::endpoint::{Endpoint, Secret, SecretSource};
use crate::model::{ModelCapabilities, Pricing};
use crate::{AiError, AiProvider, AnthropicProvider, OpenAiCompatibleProvider};

/// What a request is for. Each purpose is routed separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Purpose {
    Chat,
    Inline,
    Edit,
    Agent,
}

impl Purpose {
    pub const ALL: [Purpose; 4] = [
        Purpose::Chat,
        Purpose::Inline,
        Purpose::Edit,
        Purpose::Agent,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Purpose::Chat => "chat",
            Purpose::Inline => "inline",
            Purpose::Edit => "edit",
            Purpose::Agent => "agent",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.label() == label)
    }
}

/// Lowercase letters, digits, `-`, `_`, `.`; at most 64 bytes.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AiProviderId(String);

impl AiProviderId {
    pub fn new(id: &str) -> Result<Self, AiError> {
        if valid_id(id) {
            Ok(Self(id.to_owned()))
        } else {
            Err(AiError::NotConfigured(format!(
                "invalid provider id `{id}`"
            )))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AiProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Model names are chosen by providers (`gpt-4o-mini`, `llama3.1:8b`), so
/// only length and control characters are checked.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelId(String);

impl ModelId {
    pub fn new(id: &str) -> Result<Self, AiError> {
        if !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control) {
            Ok(Self(id.to_owned()))
        } else {
            Err(AiError::NotConfigured(format!("invalid model id `{id}`")))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Limits a model accepts; requests are checked against them before
/// dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
    pub max_context_chars: usize,
    pub max_output_bytes: usize,
}

impl Default for ModelLimits {
    fn default() -> Self {
        Self {
            max_context_chars: crate::MAX_CONTEXT_CHARS * 2,
            max_output_bytes: 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelConfig {
    pub id: ModelId,
    pub limits: ModelLimits,
    /// What the user configured (or accepted from discovery) for this
    /// model. Nothing is assumed from its name.
    pub capabilities: ModelCapabilities,
    /// Only with prices the user configured; otherwise cost is not shown.
    pub pricing: Option<Pricing>,
}

impl ModelConfig {
    pub fn new(id: ModelId) -> Self {
        Self {
            id,
            limits: ModelLimits::default(),
            capabilities: ModelCapabilities::default(),
            pricing: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// The official OpenAI API (Chat Completions streaming).
    OpenAi,
    /// The Anthropic Messages API (streaming).
    Anthropic,
    /// Any server implementing OpenAI Chat Completions streaming.
    OpenAiCompatible,
    /// An OpenAI-compatible server on this machine (Ollama, LM Studio).
    /// Loopback addresses only; Sorite never starts it.
    Local,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::OpenAi => "openai",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenAiCompatible => "openai-compatible",
            ProviderKind::Local => "local",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        [
            ProviderKind::OpenAi,
            ProviderKind::Anthropic,
            ProviderKind::OpenAiCompatible,
            ProviderKind::Local,
        ]
        .into_iter()
        .find(|k| k.label() == label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub id: AiProviderId,
    pub kind: ProviderKind,
    pub endpoint: Endpoint,
    pub secret: Option<SecretSource>,
    /// Anthropic only: the `anthropic-version` header.
    pub api_version: Option<String>,
    pub models: Vec<ModelConfig>,
}

/// Global AI configuration (never from a workspace).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AiConfig {
    /// The global switch. Off: no request is prepared or sent.
    pub enabled: bool,
    pub providers: Vec<ProviderConfig>,
    pub routes: BTreeMap<Purpose, Route>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Route {
    pub provider: AiProviderId,
    pub model: ModelId,
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// A route after validation, with what the preview and grants need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoute {
    pub purpose: Purpose,
    pub route: Route,
    pub endpoint: Endpoint,
    pub kind: ProviderKind,
    pub limits: ModelLimits,
    pub capabilities: ModelCapabilities,
    pub pricing: Option<Pricing>,
    /// The configuration generation this route came from.
    pub generation: u64,
}

/// Creates a provider client. Production uses [`default_factory`]; tests
/// inject mocks and count calls to prove laziness.
pub type ClientFactory = Arc<
    dyn Fn(&ProviderConfig, &ModelId, Option<Secret>) -> Result<Arc<dyn AiProvider>, AiError>
        + Send
        + Sync,
>;

pub fn default_factory() -> ClientFactory {
    Arc::new(|config, model, secret| {
        let capabilities = config
            .models
            .iter()
            .find(|m| m.id == *model)
            .map(|m| m.capabilities)
            .unwrap_or_default();
        match config.kind {
            ProviderKind::Anthropic => Ok(Arc::new(AnthropicProvider::new(
                config.endpoint.clone(),
                model.as_str(),
                secret,
                config.api_version.as_deref(),
                capabilities,
            )?) as Arc<dyn AiProvider>),
            kind => Ok(Arc::new(
                OpenAiCompatibleProvider::new(config.endpoint.clone(), model.as_str(), secret)?
                    .with_kind(kind, capabilities)?,
            ) as Arc<dyn AiProvider>),
        }
    })
}

/// Looks up a secret by its source name (for example an environment
/// variable). Injected so tests never touch the process environment.
pub type SecretLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct AiRegistry {
    config: AiConfig,
    generation: u64,
    factory: ClientFactory,
    secrets: SecretLookup,
    clients: BTreeMap<Route, Arc<dyn AiProvider>>,
}

impl fmt::Debug for AiRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiRegistry")
            .field("config", &self.config)
            .field("generation", &self.generation)
            .field("clients", &self.clients.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl AiRegistry {
    /// Validate `config`. Creates no client.
    pub fn new(
        config: AiConfig,
        factory: ClientFactory,
        secrets: SecretLookup,
    ) -> Result<Self, AiError> {
        validate(&config)?;
        Ok(Self {
            config,
            generation: 1,
            factory,
            secrets,
            clients: BTreeMap::new(),
        })
    }

    pub fn config(&self) -> &AiConfig {
        &self.config
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Replace the configuration. Clients are dropped and every earlier
    /// route, preview and grant becomes stale.
    pub fn set_config(&mut self, config: AiConfig) -> Result<(), AiError> {
        validate(&config)?;
        self.config = config;
        self.generation += 1;
        self.clients.clear();
        Ok(())
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.config.enabled != enabled {
            self.config.enabled = enabled;
            self.generation += 1;
            self.clients.clear();
        }
    }

    /// The route for `purpose`, without contacting anything.
    pub fn route(&self, purpose: Purpose) -> Result<ResolvedRoute, AiError> {
        if !self.config.enabled {
            return Err(AiError::Disabled);
        }
        let route = self.config.routes.get(&purpose).ok_or_else(|| {
            AiError::NotConfigured(format!("no model is configured for {}", purpose.label()))
        })?;
        let (provider, model) = self.lookup(route).expect("validated");
        if purpose == Purpose::Agent && !model.capabilities.tools {
            return Err(AiError::NotConfigured(format!(
                "{route} is routed to agent but is not configured for tool calls"
            )));
        }
        Ok(ResolvedRoute {
            purpose,
            route: route.clone(),
            endpoint: provider.endpoint.clone(),
            kind: provider.kind,
            limits: model.limits,
            capabilities: model.capabilities,
            pricing: model.pricing.clone(),
            generation: self.generation,
        })
    }

    /// The client for a route, created on first use.
    pub fn client(&mut self, route: &ResolvedRoute) -> Result<Arc<dyn AiProvider>, AiError> {
        if !self.config.enabled {
            return Err(AiError::Disabled);
        }
        if route.generation != self.generation {
            return Err(AiError::Stale("the AI configuration changed".into()));
        }
        if let Some(client) = self.clients.get(&route.route) {
            return Ok(Arc::clone(client));
        }
        let (provider, model) = self.lookup(&route.route).expect("validated");
        let secret = provider
            .secret
            .as_ref()
            .map(|source| source.resolve(&*self.secrets))
            .transpose()?;
        let client = (self.factory)(provider, &model.id, secret)?;
        self.clients
            .insert(route.route.clone(), Arc::clone(&client));
        Ok(client)
    }

    /// The provider configuration, for an explicit model-catalog request.
    pub fn provider(&self, id: &AiProviderId) -> Option<&ProviderConfig> {
        self.config.providers.iter().find(|p| p.id == *id)
    }

    /// Resolve a provider's secret (for an explicit catalog request).
    pub fn provider_secret(&self, provider: &ProviderConfig) -> Result<Option<Secret>, AiError> {
        provider
            .secret
            .as_ref()
            .map(|source| source.resolve(&*self.secrets))
            .transpose()
    }

    /// Clients created so far (tests: nothing is created eagerly).
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    fn lookup(&self, route: &Route) -> Option<(&ProviderConfig, &ModelConfig)> {
        let provider = self
            .config
            .providers
            .iter()
            .find(|p| p.id == route.provider)?;
        let model = provider.models.iter().find(|m| m.id == route.model)?;
        Some((provider, model))
    }
}

fn validate(config: &AiConfig) -> Result<(), AiError> {
    for (i, provider) in config.providers.iter().enumerate() {
        if config.providers[..i].iter().any(|p| p.id == provider.id) {
            return Err(AiError::NotConfigured(format!(
                "provider `{}` is listed twice",
                provider.id
            )));
        }
        if provider.models.is_empty() {
            return Err(AiError::NotConfigured(format!(
                "provider `{}` lists no models",
                provider.id
            )));
        }
        match provider.kind {
            ProviderKind::Local if !provider.endpoint.is_loopback() => {
                return Err(AiError::NotConfigured(format!(
                    "provider `{}` is local but `{}` is not a loopback address",
                    provider.id, provider.endpoint
                )));
            }
            ProviderKind::OpenAi | ProviderKind::Anthropic if provider.secret.is_none() => {
                return Err(AiError::NotConfigured(format!(
                    "provider `{}` ({}) needs api_key_env",
                    provider.id,
                    provider.kind.label()
                )));
            }
            ProviderKind::Anthropic => {
                if let Some(model) = provider
                    .models
                    .iter()
                    .find(|m| m.capabilities.output_tokens.is_none())
                {
                    return Err(AiError::NotConfigured(format!(
                        "model `{}` of `{}` needs max_output_tokens (Anthropic requires an output limit)",
                        model.id, provider.id
                    )));
                }
            }
            _ => {}
        }
        if provider.api_version.is_some() && provider.kind != ProviderKind::Anthropic {
            return Err(AiError::NotConfigured(format!(
                "provider `{}`: api_version applies to anthropic providers only",
                provider.id
            )));
        }
    }
    for (purpose, route) in &config.routes {
        let provider = config
            .providers
            .iter()
            .find(|p| p.id == route.provider)
            .ok_or_else(|| {
                AiError::NotConfigured(format!(
                    "{} route names unknown provider `{}`",
                    purpose.label(),
                    route.provider
                ))
            })?;
        if !provider.models.iter().any(|m| m.id == route.model) {
            return Err(AiError::NotConfigured(format!(
                "{} route names model `{}`, which `{}` does not list",
                purpose.label(),
                route.model,
                route.provider
            )));
        }
    }
    Ok(())
}
