//! User configuration: where it lives and what it contains.
//!
//! Configuration is read from the user's config directory only. A workspace
//! cannot change IDE settings, enable extensions, or point the AI provider
//! elsewhere: those are user decisions.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Environment variable overriding the configuration directory (tests,
/// portable installs, benchmarks).
pub const CONFIG_DIR_ENV: &str = "AXIOM_CONFIG_DIR";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("could not read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("could not write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error("{path} is invalid: {message}")]
    Parse { path: PathBuf, message: String },
}

/// Locations of user configuration files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub dir: PathBuf,
}

impl ConfigPaths {
    /// `$AXIOM_CONFIG_DIR`, else the platform config dir + `axiom`, else a
    /// relative `.axiom-config` as a last resort.
    pub fn discover() -> Self {
        let dir = std::env::var_os(CONFIG_DIR_ENV)
            .map(PathBuf::from)
            .or_else(|| dirs::config_dir().map(|d| d.join("axiom")))
            .unwrap_or_else(|| PathBuf::from(".axiom-config"));
        Self { dir }
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn settings(&self) -> PathBuf {
        self.dir.join("settings.toml")
    }

    pub fn trust(&self) -> PathBuf {
        self.dir.join("trust.toml")
    }

    pub fn extensions(&self) -> PathBuf {
        self.dir.join("extensions")
    }

    pub fn profiles(&self) -> PathBuf {
        self.dir.join("profiles")
    }

    /// Toolchain choices per project (such as a Python interpreter).
    pub fn toolchain_selections(&self) -> PathBuf {
        self.dir.join("toolchains.toml")
    }

    /// Conversation history, only when `[ai] keep_history` is on.
    pub fn ai_history(&self) -> PathBuf {
        self.dir.join("ai-history.json")
    }

    /// Snapshots of unsaved changes (private to the user).
    pub fn recovery(&self) -> PathBuf {
        self.dir.join("recovery")
    }
}

/// `[ai]` section of the global settings. Workspaces cannot set it. API
/// keys are never stored: only the names of environment variables.
///
/// The short form (`base_url`, `model`, `api_key_env`) configures one
/// OpenAI-compatible provider used for chat. The long form lists
/// `[[ai.providers]]` (each with a `kind`) and routes each purpose
/// (`chat`, `inline`, `edit`, `agent`) to `"provider/model"` under
/// `[ai.routes]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiSettings {
    /// The global switch.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<AiProviderSettings>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub routes: BTreeMap<String, String>,
    /// Keep conversation history in a private file in the configuration
    /// folder. Off by default; history is in memory only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_history: bool,
    /// Inline (ghost text) suggestions.
    #[serde(default, skip_serializing_if = "AiInlineSettings::is_default")]
    pub inline: AiInlineSettings,
    /// Workspace paths never shared with a model, in addition to the
    /// built-in version-control, build, dependency and secret-file rules
    /// (see `ide_ai::context::excluded_by` for the pattern syntax).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

/// `[ai.inline]`: ghost text. Suggestions always need a per-folder opt-in
/// in the editor; these settings only choose when they are asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AiInlineSettings {
    /// Ask automatically after typing pauses (manual trigger otherwise).
    pub auto: bool,
    /// Also ask automatically when the inline route is a remote provider.
    /// Separate from `auto`, because each pause sends code off the machine.
    pub auto_remote: bool,
    /// Pause after the last keystroke before an automatic request.
    pub debounce_ms: u64,
    /// Key that accepts a suggestion (a key chord such as `Tab`).
    pub accept_key: String,
    /// Key that dismisses a suggestion.
    pub dismiss_key: String,
    /// Longest suggestion shown, in lines.
    pub max_lines: usize,
}

impl Default for AiInlineSettings {
    fn default() -> Self {
        Self {
            auto: false,
            auto_remote: false,
            debounce_ms: 400,
            accept_key: "Tab".into(),
            dismiss_key: "Escape".into(),
            max_lines: 12,
        }
    }
}

impl AiInlineSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The debounce, kept between 100 ms and 5 s.
    pub fn debounce(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.debounce_ms.clamp(100, 5_000))
    }
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiProviderSettings {
    pub id: String,
    /// `openai`, `anthropic`, `openai-compatible` (the default) or
    /// `local` (a loopback server such as Ollama or LM Studio).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Anthropic only: the `anthropic-version` header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    pub models: Vec<String>,
    /// Per-model capabilities, limits and prices, keyed by model name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_options: BTreeMap<String, AiModelSettings>,
}

/// What a model supports. Nothing is inferred from a model's name; an
/// option left out is treated as unsupported or unknown.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AiModelSettings {
    /// Output limit sent with each request (required for Anthropic).
    pub max_output_tokens: Option<u32>,
    /// Context window, used to size the context budget.
    pub context_tokens: Option<u64>,
    pub tools: bool,
    pub structured_output: bool,
    /// Ask an OpenAI-shaped server to report usage in the stream.
    pub usage: bool,
    /// Prices per million tokens; cost is shown only when both are set.
    pub input_price_per_mtok: Option<f64>,
    pub output_price_per_mtok: Option<f64>,
    pub currency: Option<String>,
}

impl AiSettings {
    /// The short form: one provider for chat.
    pub fn single(base_url: &str, model: &str, api_key_env: Option<&str>) -> Self {
        Self {
            enabled: true,
            base_url: Some(base_url.to_owned()),
            model: Some(model.to_owned()),
            api_key_env: api_key_env.map(str::to_owned),
            providers: Vec::new(),
            routes: BTreeMap::new(),
            keep_history: false,
            inline: AiInlineSettings::default(),
            exclude: Vec::new(),
        }
    }

    /// Validate into the AI registry configuration. Nothing is contacted.
    pub fn to_config(&self) -> Result<ide_ai::registry::AiConfig, ide_ai::AiError> {
        use ide_ai::registry::{
            AiConfig, AiProviderId, ModelConfig, ModelId, ModelLimits, ProviderConfig,
            ProviderKind, Purpose, Route,
        };
        use ide_ai::{AiError, Endpoint, ModelCapabilities, Pricing, SecretSource};
        let mut providers = Vec::new();
        let mut routes = BTreeMap::new();
        let provider = |settings: &AiProviderSettings| {
            let kind = match settings.kind.as_deref() {
                None => ProviderKind::OpenAiCompatible,
                Some(label) => ProviderKind::from_label(label).ok_or_else(|| {
                    AiError::NotConfigured(format!(
                        "provider `{}`: unknown kind `{label}` (use openai, anthropic, openai-compatible or local)",
                        settings.id
                    ))
                })?,
            };
            if let Some(name) = settings
                .model_options
                .keys()
                .find(|m| !settings.models.contains(m))
            {
                return Err(AiError::NotConfigured(format!(
                    "provider `{}`: model_options names `{name}`, which models does not list",
                    settings.id
                )));
            }
            Ok::<_, AiError>(ProviderConfig {
                id: AiProviderId::new(&settings.id)?,
                kind,
                endpoint: Endpoint::parse(&settings.base_url)?,
                secret: settings.api_key_env.clone().map(SecretSource::Env),
                api_version: settings.api_version.clone(),
                models: settings
                    .models
                    .iter()
                    .map(|m| {
                        let options = settings.model_options.get(m).cloned().unwrap_or_default();
                        let pricing =
                            match (options.input_price_per_mtok, options.output_price_per_mtok) {
                                (Some(input), Some(output)) => Some(Pricing::per_million(
                                    input,
                                    output,
                                    options.currency.as_deref().unwrap_or("USD"),
                                )?),
                                (None, None) => None,
                                _ => {
                                    return Err(AiError::NotConfigured(format!(
                                        "model `{m}`: set both input and output prices, or neither"
                                    )));
                                }
                            };
                        Ok(ModelConfig {
                            id: ModelId::new(m)?,
                            limits: ModelLimits::default(),
                            capabilities: ModelCapabilities {
                                tools: options.tools,
                                structured_output: options.structured_output,
                                usage: options.usage,
                                context_tokens: options.context_tokens,
                                output_tokens: options.max_output_tokens,
                            },
                            pricing,
                        })
                    })
                    .collect::<Result<_, AiError>>()?,
            })
        };
        match (&self.base_url, &self.model) {
            (Some(url), Some(model)) => {
                providers.push(provider(&AiProviderSettings {
                    id: "default".into(),
                    kind: None,
                    base_url: url.clone(),
                    api_key_env: self.api_key_env.clone(),
                    api_version: None,
                    models: vec![model.clone()],
                    model_options: BTreeMap::new(),
                })?);
                routes.insert(
                    Purpose::Chat,
                    Route {
                        provider: AiProviderId::new("default")?,
                        model: ModelId::new(model)?,
                    },
                );
            }
            (None, None) => {}
            _ => {
                return Err(AiError::NotConfigured(
                    "set both base_url and model, or neither".into(),
                ));
            }
        }
        for p in &self.providers {
            providers.push(provider(p)?);
        }
        for (purpose, target) in &self.routes {
            let purpose = Purpose::from_label(purpose)
                .ok_or_else(|| AiError::NotConfigured(format!("unknown purpose `{purpose}`")))?;
            let (provider, model) = target.split_once('/').ok_or_else(|| {
                AiError::NotConfigured(format!("route `{target}` must be `provider/model`"))
            })?;
            routes.insert(
                purpose,
                Route {
                    provider: AiProviderId::new(provider)?,
                    model: ModelId::new(model)?,
                },
            );
        }
        Ok(AiConfig {
            enabled: self.enabled,
            providers,
            routes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// Active profile id.
    pub profile: String,
    /// Theme id chosen by the user; `None` uses the profile default.
    pub theme: Option<String>,
    pub font_size: f32,
    pub disabled_extensions: BTreeSet<String>,
    pub ai: Option<AiSettings>,
    pub editor: EditorSettings,
    /// Shortcut overrides: command id → key chord such as `"Ctrl+Shift+F"`.
    /// An empty string removes the default shortcut.
    pub keybindings: BTreeMap<String, String>,
    /// Predictive debugging (`[prediction]`).
    pub prediction: crate::prediction::PredictionSettings,
}

/// Typing conveniences; both default to on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EditorSettings {
    pub auto_indent: bool,
    pub auto_close_brackets: bool,
    /// Ask the language server for completions while typing an identifier
    /// (after `completion_delay_ms`) or a trigger character. Manual
    /// completion (Ctrl+Space) works either way.
    pub auto_completion: bool,
    /// Typing pause before automatic completion, 0–2000 ms.
    pub completion_delay_ms: u64,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            auto_indent: true,
            auto_close_brackets: true,
            auto_completion: true,
            completion_delay_ms: 150,
        }
    }
}

impl EditorSettings {
    pub fn edit_options(self) -> ide_text::EditOptions {
        ide_text::EditOptions {
            auto_indent: self.auto_indent,
            auto_close: self.auto_close_brackets,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profile: "generic".into(),
            theme: None,
            font_size: 14.0,
            disabled_extensions: BTreeSet::new(),
            ai: None,
            editor: EditorSettings::default(),
            keybindings: BTreeMap::new(),
            prediction: crate::prediction::PredictionSettings::default(),
        }
    }
}

impl Settings {
    /// Load settings; a missing file yields defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|err| ConfigError::Parse {
                path: path.to_path_buf(),
                message: err.to_string(),
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let text = toml::to_string_pretty(self).map_err(|err| ConfigError::Parse {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        write_config_file(path, &text)
    }
}

/// Bounds on stored conversation history.
pub const AI_HISTORY_TURNS: usize = 50;
pub const AI_HISTORY_BYTES: usize = 256 * 1024;

/// Load stored conversation history; a missing or unreadable file gives an
/// empty history.
pub fn load_ai_history(paths: &ConfigPaths) -> ide_ai::conversation::Conversation {
    let text = crate::fsio::read_bounded(&paths.ai_history(), AI_HISTORY_BYTES * 2)
        .ok()
        .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    ide_ai::conversation::Conversation::from_json(&text, AI_HISTORY_TURNS, AI_HISTORY_BYTES)
}

/// Write history to a file only the user can read.
pub fn save_ai_history(
    paths: &ConfigPaths,
    conversation: &ide_ai::conversation::Conversation,
) -> Result<(), ConfigError> {
    write_config_file(&paths.ai_history(), &conversation.to_json())
}

/// Delete stored history.
pub fn clear_ai_history(paths: &ConfigPaths) -> Result<(), ConfigError> {
    match fs::remove_file(paths.ai_history()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ConfigError::Write {
            path: paths.ai_history(),
            source,
        }),
    }
}

pub(crate) fn write_config_file(path: &Path, text: &str) -> Result<(), ConfigError> {
    crate::fsio::replace_owned_file(path, text.as_bytes()).map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ConfigPaths::at(dir.path().join("cfg"));
        let mut settings = Settings::load(&paths.settings()).unwrap();
        assert_eq!(settings, Settings::default());
        settings.theme = Some("builtin.light".into());
        settings.disabled_extensions.insert("a.b".into());
        settings.ai = Some(AiSettings::single(
            "http://localhost:11434/v1",
            "llama",
            None,
        ));
        settings.save(&paths.settings()).unwrap();
        assert_eq!(Settings::load(&paths.settings()).unwrap(), settings);
    }

    #[test]
    fn ai_history_is_private_bounded_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ConfigPaths::at(dir.path().join("cfg"));
        assert!(load_ai_history(&paths).is_empty());
        let mut history =
            ide_ai::conversation::Conversation::new(AI_HISTORY_TURNS, AI_HISTORY_BYTES);
        history.push("what is token=abcdefghijklmnop", "an answer");
        save_ai_history(&paths, &history).unwrap();
        let stored = fs::read_to_string(paths.ai_history()).unwrap();
        assert!(
            !stored.contains("abcdefghijklmnop"),
            "redacted before storing"
        );
        assert_eq!(load_ai_history(&paths), history);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(paths.ai_history())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "only the user can read it");
        }
        clear_ai_history(&paths).unwrap();
        assert!(!paths.ai_history().exists());
        clear_ai_history(&paths).unwrap();
    }

    #[test]
    fn ai_provider_kinds_capabilities_and_prices_are_configured() {
        let settings: Settings = toml::from_str(
            r#"
[[ai.providers]]
id = "claude"
kind = "anthropic"
base_url = "https://api.anthropic.com/v1"
api_key_env = "ANTHROPIC_API_KEY"
models = ["model-a"]

[ai.providers.model_options."model-a"]
max_output_tokens = 4096
context_tokens = 200000
tools = true
input_price_per_mtok = 3.0
output_price_per_mtok = 15.0

[[ai.providers]]
id = "ollama"
kind = "local"
base_url = "http://localhost:11434/v1"
models = ["llama"]

[ai.routes]
chat = "claude/model-a"
inline = "ollama/llama"
"#,
        )
        .unwrap();
        let config = settings.ai.unwrap().to_config().unwrap();
        let claude = &config.providers[0];
        assert_eq!(claude.kind, ide_ai::registry::ProviderKind::Anthropic);
        let model = &claude.models[0];
        assert_eq!(model.capabilities.output_tokens, Some(4096));
        assert!(model.capabilities.tools && !model.capabilities.usage);
        assert_eq!(
            model.pricing.as_ref().unwrap().input_micros_per_mtok,
            3_000_000
        );
        assert_eq!(
            config.providers[1].kind,
            ide_ai::registry::ProviderKind::Local
        );
        // Validation happens when the registry is built.
        let registry = ide_ai::registry::AiRegistry::new(
            config,
            ide_ai::registry::default_factory(),
            std::sync::Arc::new(|_| None),
        );
        assert!(registry.is_ok());

        let bad = |text: &str| {
            toml::from_str::<Settings>(text)
                .map_err(|e| e.to_string())
                .and_then(|s| s.ai.unwrap().to_config().map_err(|e| e.to_string()))
                .and_then(|c| {
                    ide_ai::registry::AiRegistry::new(
                        c,
                        ide_ai::registry::default_factory(),
                        std::sync::Arc::new(|_| None),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                })
                .unwrap_err()
        };
        assert!(bad("[[ai.providers]]\nid = \"x\"\nkind = \"gemini\"\nbase_url = \"https://a.example/v1\"\nmodels = [\"m\"]\n").contains("unknown kind"));
        assert!(bad("[[ai.providers]]\nid = \"x\"\nkind = \"local\"\nbase_url = \"https://a.example/v1\"\nmodels = [\"m\"]\n").contains("loopback"));
        assert!(bad("[[ai.providers]]\nid = \"x\"\nkind = \"anthropic\"\nbase_url = \"https://a.example/v1\"\napi_key_env = \"K\"\nmodels = [\"m\"]\n").contains("max_output_tokens"));
        assert!(bad("[[ai.providers]]\nid = \"x\"\nkind = \"openai\"\nbase_url = \"https://a.example/v1\"\nmodels = [\"m\"]\n").contains("api_key_env"));
    }

    #[test]
    fn ai_settings_route_purposes_to_configured_providers() {
        use ide_ai::registry::Purpose;
        let settings: Settings = toml::from_str(
            r#"
[ai]
enabled = false

[[ai.providers]]
id = "local"
base_url = "http://127.0.0.1:11434/v1"
models = ["small", "large"]

[[ai.providers]]
id = "hosted"
base_url = "https://api.example.com/v1"
api_key_env = "EXAMPLE_KEY"
models = ["pro"]

[ai.routes]
chat = "hosted/pro"
inline = "local/small"
"#,
        )
        .unwrap();
        let config = settings.ai.unwrap().to_config().unwrap();
        assert!(!config.enabled);
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.routes[&Purpose::Chat].to_string(), "hosted/pro");
        assert_eq!(config.routes[&Purpose::Inline].to_string(), "local/small");
        assert!(
            !config.routes.contains_key(&Purpose::Agent),
            "no implicit fallback"
        );
    }

    #[test]
    fn ai_settings_reject_unsafe_endpoints_and_bad_routes() {
        let unsafe_urls = [
            "http://api.example.com/v1",
            "https://user:secret@api.example.com/v1",
            "https://api.example.com/v1?key=secret",
        ];
        for url in unsafe_urls {
            let err = AiSettings::single(url, "m", None).to_config().unwrap_err();
            assert!(!err.to_string().contains("secret"), "{err}");
        }
        let mut settings = AiSettings::single("http://localhost:11434/v1", "m", None);
        settings.routes.insert("chat".into(), "no-slash".into());
        assert!(settings.to_config().is_err());
        let mut settings = AiSettings::single("http://localhost:11434/v1", "m", None);
        settings.routes.insert("dream".into(), "default/m".into());
        assert!(settings.to_config().is_err());
    }

    #[test]
    fn invalid_settings_report_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, "font_size = \"big\"").unwrap();
        let err = Settings::load(&path).unwrap_err();
        assert!(err.to_string().contains("settings.toml"), "{err}");
        fs::write(&path, "api_key = \"x\"").unwrap();
        assert!(
            Settings::load(&path).is_err(),
            "unknown keys such as raw API keys are rejected"
        );
    }
}
