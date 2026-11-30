use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use copilot_sdk::{
    handler::PermissionHandler,
    session_events::SessionModelChangeData,
    types::{
        DeliveryMode, MessageOptions, Model, ResumeSessionOptions, SessionEvent, SessionId,
        SetModelOptions,
    },
    Client, ClientOptions, Error as SdkError,
};
use serde_json::Value;

use crate::config::AppConfig;
use crate::events::{BannerSeverity, EventUpdate};
use crate::permissions::{permission_handler, ApprovalRequest};
use crate::provider::{ProviderRegistry, ProviderSettings};
use crate::provider_config::{
    self, CopilotDefaults, ProviderConfigError, ProviderConfigFile, ProviderIdentity,
    ProviderProfile, RESERVED_COPILOT_PROVIDER_NAME,
};
use crate::skills::{SkillCatalog, SkillSelection};
use crate::toolset::{Toolset, ToolsetProvenance};

pub const MAX_RECOVERY_ATTEMPTS: usize = 3;
const RECOVERY_INSTRUCTION: &str = "The client transport failed while a tool call may have been in flight. Its outcome is unknown. Before continuing, inspect the relevant state; do not assume success and do not retry the operation blindly.";
const RECOVERY_DISPLAY_PROMPT: &str =
    "Connection recovered. Verify any in-flight tool outcome before continuing.";

fn recovery_message() -> MessageOptions {
    MessageOptions::new(RECOVERY_INSTRUCTION)
        .with_display_prompt(RECOVERY_DISPLAY_PROMPT)
        .with_mode(DeliveryMode::Immediate)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionIdentity {
    session_id: SessionId,
    start_time: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveModelOptions {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_tier: Option<String>,
}

pub struct AppRuntime {
    pub client: Client,
    pub permission_requests: tokio::sync::mpsc::UnboundedReceiver<ApprovalRequest>,
    permission_handler: Arc<dyn PermissionHandler>,
    pub session: copilot_sdk::session::Session,
    pub models: Vec<Model>,
    pub provider_registry: Option<ProviderRegistry>,
    /// One [`EventUpdate::Banner`] per configured provider that failed discovery at startup
    /// (spec §4.2). Drained by the caller (the TUI's startup loop) once `AppRuntime` is handed
    /// off, the same way `skill_catalog.diagnostics()` is drained today.
    pub startup_banners: Vec<EventUpdate>,
    pub working_directory: PathBuf,
    pub active_model_options: ActiveModelOptions,
    pub active_toolset: Toolset,
    pub toolset_provenance: ToolsetProvenance,
    pub skill_catalog: SkillCatalog,
    pub active_skill_selection: SkillSelection,
    startup_config: AppConfig,
    /// The in-memory provider config struct that startup already loaded/validated (spec §5.5) —
    /// never reloaded from disk here. `switch_model` and the Ctrl+P picker's provider-changing
    /// path mutate this, then call `persist_config()` to write it back out.
    provider_config: ProviderConfigFile,
    /// Where `provider_config` was loaded from and is written back to.
    provider_config_path: PathBuf,
    session_start_time: Option<String>,
    conversation_has_history: bool,
    /// Claude settings hooks, also fired directly for `Notification` and `PreCompact`.
    pub claude_hooks: Option<Arc<crate::claude_hooks::ClaudeHooks>>,
    /// MCP servers from Claude config files enabled for this conversation (`/mcp enable`).
    enabled_mcp_servers: std::collections::BTreeSet<String>,
    /// `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` as a fraction; unset, picopilot compacts between turns
    /// once the output reserve is reached (see `claude_hooks::compaction_point`).
    pub compact_at: Option<f64>,
    runtime_compaction_threshold: Option<f64>,
}

fn apply_active_model_options(config: &mut ResumeSessionOptions, options: &ActiveModelOptions) {
    config.model = options.model.clone();
    config.inference.reasoning_effort = options.reasoning_effort.clone();
    config.inference.context_tier = options.context_tier.clone();
}

fn apply_optional_active_model_options(
    config: &mut ResumeSessionOptions,
    options: Option<&ActiveModelOptions>,
) {
    if let Some(options) = options {
        apply_active_model_options(config, options);
    }
}

fn apply_toolset(
    config: ResumeSessionOptions,
    toolset: Toolset,
    working_directory: &Path,
) -> ResumeSessionOptions {
    config.with_tools(|tools| {
        tools
            .with_available_tools(toolset.available_tools())
            .with_excluded_tools(crate::toolset::EXCLUDED_TOOLS.iter().copied())
            .with_definitions(crate::lean_tools::definitions(working_directory, toolset))
    })
}

fn model_from_history(events: &[SessionEvent]) -> Option<String> {
    events.iter().rev().find_map(|event| {
        (event.event_type == "session.model_change")
            .then(|| event.typed_data::<SessionModelChangeData>())
            .flatten()
            .map(|data| data.new_model)
    })
}

fn restored_model(usage_model: Option<String>, events: &[SessionEvent]) -> Option<String> {
    usage_model.or_else(|| model_from_history(events))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolsetTransition {
    ReplaceEmpty,
    ResumeExisting,
}

fn toolset_transition(conversation_has_history: bool) -> ToolsetTransition {
    if conversation_has_history {
        ToolsetTransition::ResumeExisting
    } else {
        ToolsetTransition::ReplaceEmpty
    }
}

fn apply_provider_registry(
    config: ResumeSessionOptions,
    registry: Option<&ProviderRegistry>,
) -> ResumeSessionOptions {
    match registry {
        Some(registry) => config.with_inference(|inference| {
            inference
                .with_providers(registry.providers().to_vec())
                .with_models(registry.models().to_vec())
        }),
        None => config,
    }
}

/// Resolves the remembered `default_model`/`default_reasoning_effort`/`default_context_tier` for
/// whichever config block backs `default_provider` (spec §1.2) — the `copilot` block if
/// `default_provider` is `"copilot"`, otherwise the matching `providers` entry. Returns `None` when
/// that block is absent or has no remembered model yet, in which case startup falls back to
/// today's behavior (empty `ActiveModelOptions`, whatever model the CLI auto-selects). This is the
/// read-side counterpart to `apply_model_switch_to_config`, which writes into the same blocks.
fn remembered_model_options(config: &ProviderConfigFile) -> Option<ActiveModelOptions> {
    let (default_model, reasoning_effort, context_tier) =
        match ProviderIdentity::parse(&config.default_provider) {
            ProviderIdentity::Copilot => {
                let defaults = config.copilot.as_ref()?;
                (
                    defaults.default_model.clone(),
                    defaults.default_reasoning_effort.clone(),
                    defaults.default_context_tier.clone(),
                )
            }
            ProviderIdentity::Named(name) => {
                let profile = config.providers.get(&name)?;
                (
                    profile.default_model.clone(),
                    profile.default_reasoning_effort.clone(),
                    profile.default_context_tier.clone(),
                )
            }
        };

    default_model.map(|model| ActiveModelOptions {
        model: Some(model),
        reasoning_effort,
        context_tier,
    })
}

/// A remembered `default_model`/`default_reasoning_effort`/`default_context_tier` (spec §1.2) that
/// no longer matches what the resolved provider(s) actually offer at startup. Spec §1.4: this MUST
/// surface exactly as an invalid `--model` flag did before ticket 2 removed that flag — a runtime
/// error, not a config-file error — so the shape and wording here deliberately mirrors the old
/// `config::ConfigError` this replaces.
#[derive(Debug)]
pub enum RememberedModelError {
    ModelNotFound {
        model: String,
        available: Vec<String>,
    },
    ReasoningEffortNotSupported {
        model: String,
        effort: String,
        supported: Vec<String>,
    },
    ContextTierNotSupported {
        model: String,
        tier: String,
        supported: Vec<String>,
    },
}

impl fmt::Display for RememberedModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotFound { model, available } => write!(
                formatter,
                "remembered model '{model}' was not found; available models: {}",
                available.join(", ")
            ),
            Self::ReasoningEffortNotSupported {
                model,
                effort,
                supported,
            } => write!(
                formatter,
                "remembered reasoning effort '{effort}' is not supported by model '{model}'; supported values: {}",
                supported.join(", ")
            ),
            Self::ContextTierNotSupported {
                model,
                tier,
                supported,
            } => write!(
                formatter,
                "remembered context tier '{tier}' is not supported by model '{model}'; supported values: {}",
                supported.join(", ")
            ),
        }
    }
}

impl std::error::Error for RememberedModelError {}

/// Validates a remembered `ActiveModelOptions` (spec §1.4) against what startup actually resolved:
/// `known_models` (the hosted Copilot catalog, i.e. `client.list_models()`) and, separately,
/// `provider_registry`'s qualified model ids. A model owned by a configured provider is only
/// checked for existence — `ProviderModelConfig` carries no reasoning-effort/context-tier
/// capability metadata to validate against, matching `switch_model`, which likewise never validates
/// those for provider-registry models today.
fn validate_remembered_model(
    options: &ActiveModelOptions,
    known_models: &[Model],
    provider_registry: Option<&ProviderRegistry>,
) -> Result<(), RememberedModelError> {
    let Some(model_id) = options.model.as_deref() else {
        return Ok(());
    };

    if provider_registry.is_some_and(|registry| {
        registry
            .qualified_model_ids()
            .iter()
            .any(|candidate| candidate == model_id)
    }) {
        return Ok(());
    }

    let Some(model) = known_models
        .iter()
        .find(|candidate| candidate.id == model_id)
    else {
        return Err(RememberedModelError::ModelNotFound {
            model: model_id.to_string(),
            available: known_models
                .iter()
                .map(|candidate| candidate.id.clone())
                .collect(),
        });
    };

    if let Some(effort) = options.reasoning_effort.as_deref() {
        let supported = model
            .supported_reasoning_efforts
            .clone()
            .unwrap_or_default();
        if !supported.iter().any(|candidate| candidate == effort) {
            return Err(RememberedModelError::ReasoningEffortNotSupported {
                model: model.id.clone(),
                effort: effort.to_string(),
                supported,
            });
        }
    }

    if let Some(tier) = options.context_tier.as_deref() {
        let supported = crate::config::supported_context_tiers(model);
        if !supported.iter().any(|candidate| candidate == tier) {
            return Err(RememberedModelError::ContextTierNotSupported {
                model: model.id.clone(),
                tier: tier.to_string(),
                supported,
            });
        }
    }

    Ok(())
}

/// Which config provider (a `providers` key, or `"copilot"`) a just-switched-to model belongs to.
/// `model` is the id `switch_model` was called with — either a bare Copilot model id, or a
/// registry-qualified `provider/id` (spec §4). This mirrors `AppRuntime::is_local_model`'s lookup,
/// but returns the owning provider's name rather than a yes/no.
fn provider_owning_model(model: &str, provider_registry: Option<&ProviderRegistry>) -> String {
    provider_registry
        .and_then(|registry| {
            registry
                .models()
                .iter()
                .find(|candidate| format!("{}/{}", candidate.provider, candidate.id) == model)
                .map(|candidate| candidate.provider.clone())
        })
        .unwrap_or_else(|| RESERVED_COPILOT_PROVIDER_NAME.to_string())
}

/// Mutates `config` in memory for a model switch to `model` under `provider` (spec §5.5): sets
/// `default_provider` to `provider` (this is "the Ctrl+P picker's provider-changing path" — in
/// this codebase switching to a model owned by a different provider *is* the provider switch, per
/// spec §3.5's "last used" tie-break), and updates that provider's `default_model`/
/// `default_reasoning_effort`/`default_context_tier` — the `copilot` block if `provider` is
/// `"copilot"`, otherwise the matching entry under `providers`. Never touches any other provider's
/// block. Does not persist anything itself — callers persist via `AppRuntime::persist_config`.
fn apply_model_switch_to_config(
    config: &mut ProviderConfigFile,
    provider: &str,
    model: &str,
    reasoning_effort: Option<String>,
    context_tier: Option<String>,
) {
    config.default_provider = provider.to_string();

    match ProviderIdentity::parse(provider) {
        ProviderIdentity::Copilot => {
            let defaults = config.copilot.get_or_insert_with(CopilotDefaults::default);
            defaults.default_model = Some(model.to_string());
            defaults.default_reasoning_effort = reasoning_effort;
            defaults.default_context_tier = context_tier;
        }
        ProviderIdentity::Named(name) => {
            if let Some(profile) = config.providers.get_mut(&name) {
                profile.default_model = Some(model.to_string());
                profile.default_reasoning_effort = reasoning_effort;
                profile.default_context_tier = context_tier;
            }
        }
    }
    // `Named(name)` with no matching profile: `provider` names neither `"copilot"` nor a
    // configured profile. Unreachable in practice (`provider_owning_model` only ever returns a
    // name it read out of the same `provider_registry` that was itself built from
    // `config.providers`), but silently doing nothing rather than panicking keeps a
    // startup/config mismatch non-fatal.
}

/// An `AppRuntime` wired to an in-process JSON-RPC responder instead of the Copilot CLI.
#[cfg(test)]
pub(crate) mod offline {
    use clap::Parser;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    use super::{ActiveModelOptions, AppRuntime};
    use crate::provider_config::ProviderConfigFile;
    use crate::toolset::{Toolset, ToolsetProvenance};

    /// Answers `session.create`, `session.getMetadata` and `session.detach`; any other RPC panics.
    pub(crate) async fn runtime() -> (AppRuntime, tokio::task::JoinHandle<()>) {
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client_stream);
        let client = copilot_sdk::Client::from_streams(
            copilot_sdk::ClientMode::CodingAgent,
            reader,
            writer,
            ".".into(),
        )
        .expect("offline client");
        let server = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server_stream);
            let mut reader = tokio::io::BufReader::new(reader);
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                    break;
                }
                let length: usize = header
                    .trim()
                    .strip_prefix("Content-Length: ")
                    .and_then(|length| length.parse().ok())
                    .expect("Content-Length header");
                let mut separator = String::new();
                reader
                    .read_line(&mut separator)
                    .await
                    .expect("header separator");
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.expect("request body");
                let request: serde_json::Value = serde_json::from_slice(&body).expect("JSON-RPC");
                let result = match request["method"].as_str().unwrap_or_default() {
                    "session.create" => {
                        serde_json::json!({"sessionId": request["params"]["sessionId"]})
                    }
                    "session.getMetadata" => serde_json::json!({"session": null}),
                    "session.detach" => serde_json::json!({"success": true}),
                    method => panic!("unexpected RPC: {method}"),
                };
                let response =
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        .to_string();
                let frame = format!("Content-Length: {}\r\n\r\n{response}", response.len());
                if writer.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let session = client
            .create_session(Default::default())
            .await
            .expect("offline session");
        let (permission_handler, permission_requests) =
            crate::permissions::permission_handler(".".into(), false, false, Default::default());
        let runtime = AppRuntime {
            client,
            permission_requests,
            permission_handler,
            session,
            models: Vec::new(),
            provider_registry: None,
            startup_banners: Vec::new(),
            working_directory: ".".into(),
            active_model_options: ActiveModelOptions::default(),
            active_toolset: Toolset::shell_only(),
            toolset_provenance: ToolsetProvenance::User,
            skill_catalog: Default::default(),
            active_skill_selection: crate::skills::SkillSelection::none(),
            startup_config: crate::config::AppConfig::try_parse_from(["picopilot"])
                .expect("default config"),
            provider_config: ProviderConfigFile::new("copilot"),
            provider_config_path: ".unused".into(),
            session_start_time: None,
            conversation_has_history: false,
            claude_hooks: None,
            compact_at: None,
            enabled_mcp_servers: Default::default(),
            runtime_compaction_threshold: None,
        };
        (runtime, server)
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use copilot_sdk::types::{Model, ResumeSessionOptions, SessionId};

    use super::{
        apply_active_model_options, apply_documented_openai_model_metadata,
        apply_model_switch_to_config, apply_optional_active_model_options, apply_provider_registry,
        apply_toolset, client_options_for, discover_provider_registry, merge_hosted_model_metadata,
        model_from_history, models_from_session_catalog, provider_owning_model, recovery_backoff,
        recovery_message, remembered_model_options, restored_model, toolset_transition,
        validate_remembered_model, verify_session_identity, ActiveModelOptions, CatalogError,
        RememberedModelError, SessionIdentity, ToolsetTransition, RECOVERY_DISPLAY_PROMPT,
        RECOVERY_INSTRUCTION,
    };
    use crate::events::EventUpdate;
    use crate::provider::{ProviderRegistry, ProviderSettings};
    use crate::provider_config::{CopilotDefaults, ProviderConfigFile, ProviderProfile};
    use crate::toolset::Toolset;

    #[test]
    fn named_default_keeps_the_hosted_copilot_catalog_when_copilot_is_configured() {
        let mut config = ProviderConfigFile::new("ollama");
        config.copilot = Some(CopilotDefaults::default());
        config.providers.insert(
            "ollama".to_string(),
            ProviderProfile::new("http://localhost:11434/v1"),
        );

        let options = client_options_for(
            &crate::config::AppConfig::try_parse_from(["picopilot"]).unwrap(),
            std::path::Path::new("."),
            &config,
        );

        assert_ne!(options.github.use_logged_in_user, Some(false));
        assert!(
            options.models.on_list_models.is_none(),
            "Copilot's hosted model discovery must not be replaced by the local-only catalog"
        );
    }

    #[test]
    fn local_only_configuration_keeps_copilot_optional() {
        let mut config = ProviderConfigFile::new("ollama");
        config.providers.insert(
            "ollama".to_string(),
            ProviderProfile::new("http://localhost:11434/v1"),
        );

        let options = client_options_for(
            &crate::config::AppConfig::try_parse_from(["picopilot"]).unwrap(),
            std::path::Path::new("."),
            &config,
        );

        assert_eq!(options.github.use_logged_in_user, Some(false));
        assert!(options.models.on_list_models.is_some());
    }

    #[test]
    fn resume_configuration_restores_active_model_options() {
        let mut config = ResumeSessionOptions::new(SessionId::from("session-1"));
        let options = ActiveModelOptions {
            model: Some("gpt-5".to_string()),
            reasoning_effort: Some("high".to_string()),
            context_tier: Some("long_context".to_string()),
        };

        apply_active_model_options(&mut config, &options);

        assert_eq!(config.model.as_deref(), Some("gpt-5"));
        assert_eq!(config.inference.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            config.inference.context_tier.as_deref(),
            Some("long_context")
        );
    }

    #[test]
    fn resume_identity_requires_the_same_session_and_start_time() {
        let expected = SessionIdentity {
            session_id: SessionId::from("session-1"),
            start_time: Some("2026-08-31T12:00:00Z".to_string()),
        };
        let actual = expected.clone();

        verify_session_identity(&expected, &actual)
            .expect("matching session identity should be accepted");
        assert!(verify_session_identity(
            &expected,
            &SessionIdentity {
                session_id: SessionId::from("session-2"),
                ..actual.clone()
            }
        )
        .is_err());
        assert!(verify_session_identity(
            &expected,
            &SessionIdentity {
                start_time: Some("2026-08-31T12:01:00Z".to_string()),
                ..actual
            }
        )
        .is_err());
    }

    #[test]
    fn recovery_backoff_grows_with_each_attempt() {
        assert_eq!(recovery_backoff(1).as_millis(), 250);
        assert_eq!(recovery_backoff(2).as_millis(), 500);
        assert_eq!(recovery_backoff(3).as_millis(), 1_000);
    }

    #[test]
    fn recovery_message_tells_the_agent_to_verify_unknown_tool_state_immediately() {
        let message = recovery_message();

        assert_eq!(message.prompt, RECOVERY_INSTRUCTION);
        assert_eq!(
            message.display_prompt.as_deref(),
            Some(RECOVERY_DISPLAY_PROMPT)
        );
        assert_eq!(
            message.mode,
            Some(copilot_sdk::types::DeliveryMode::Immediate)
        );
    }

    #[test]
    fn resume_configuration_reuses_the_additive_provider_registry() {
        let settings = ProviderSettings::default_for("http://localhost:11434/v1").unwrap();
        let registry = ProviderRegistry::from_model_ids(&settings, ["qwen:7b"]).unwrap();
        let config = apply_provider_registry(
            ResumeSessionOptions::new(SessionId::from("session-1")),
            Some(&registry),
        );

        assert_eq!(config.inference.providers.as_ref().map(Vec::len), Some(1));
        assert_eq!(config.inference.models.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            config.inference.models.as_ref().unwrap()[0].provider,
            "local"
        );
        assert_eq!(config.inference.models.as_ref().unwrap()[0].id, "qwen:7b");
    }

    #[test]
    fn resume_configuration_serializes_the_active_toolset_explicitly() {
        let config = apply_toolset(
            ResumeSessionOptions::new(SessionId::from("session-1")),
            Toolset::empty(),
            std::path::Path::new("."),
        );
        assert_eq!(config.tools.definitions.as_ref().map(Vec::len), Some(0));

        assert_eq!(config.tools.available_tools, Some(Vec::new()));
        assert_eq!(config.tools.excluded_tools.as_ref().map(Vec::len), Some(2));
    }

    #[test]
    fn restored_model_prefers_usage_metrics_then_model_change_history() {
        let history = vec![copilot_sdk::types::SessionEvent {
            id: "event-1".to_string(),
            timestamp: "2026-08-31T12:00:00Z".to_string(),
            parent_id: None,
            ephemeral: None,
            agent_id: None,
            debug_cli_received_at_ms: None,
            debug_ws_forwarded_at_ms: None,
            event_type: "session.model_change".to_string(),
            data: serde_json::json!({"newModel":"gpt-5"}),
        }];

        assert_eq!(model_from_history(&history).as_deref(), Some("gpt-5"));
        assert_eq!(
            restored_model(Some("local/qwen:7b".to_string()), &history).as_deref(),
            Some("local/qwen:7b")
        );
        assert_eq!(restored_model(None, &history).as_deref(), Some("gpt-5"));
    }

    #[test]
    fn empty_sessions_are_replaced_instead_of_resumed_for_toolset_changes() {
        assert_eq!(toolset_transition(false), ToolsetTransition::ReplaceEmpty);
        assert_eq!(toolset_transition(true), ToolsetTransition::ResumeExisting);
    }

    #[test]
    fn resume_configuration_can_omit_model_overrides_for_historical_bootstrap() {
        let mut config = ResumeSessionOptions::new(SessionId::from("session-1"));
        apply_optional_active_model_options(&mut config, None);

        assert!(config.model.is_none());
        assert!(config.inference.reasoning_effort.is_none());
        assert!(config.inference.context_tier.is_none());
    }

    #[test]
    fn decodes_hosted_and_provider_models_from_the_session_catalog() {
        let models = models_from_session_catalog(vec![
            serde_json::json!({
                "id": "gpt-5",
                "name": "GPT-5",
                "capabilities": {}
            }),
            serde_json::json!({"id": "local/qwen:7b", "name": "local/qwen:7b"}),
        ])
        .expect("representative session catalog should decode");

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-5");
        assert_eq!(models[1].id, "local/qwen:7b");
        assert!(models[1].billing.is_none());
        assert!(models[1].supported_reasoning_efforts.is_none());
        assert!(models[1].supported_context_tiers.is_none());
        assert!(models[1].capabilities.limits.is_none());
    }

    #[test]
    fn restores_hosted_metadata_when_external_provider_catalog_omits_it() {
        let session_models = models_from_session_catalog(vec![
            serde_json::json!({"id": "gpt-5", "name": "GPT-5", "capabilities": {}}),
            serde_json::json!({"id": "ollama/qwen3", "name": "ollama/qwen3"}),
        ])
        .expect("session catalog should decode");
        let hosted_models: Vec<Model> = serde_json::from_value(serde_json::json!([
            {
                "id": "gpt-5",
                "name": "GPT-5",
                "billing": {
                    "tokenPrices": {
                        "inputPrice": 2.5,
                        "outputPrice": 15.0
                    }
                },
                "capabilities": {}
            }
        ]))
        .expect("hosted catalog should decode");

        let merged = merge_hosted_model_metadata(session_models, &hosted_models);

        let hosted = merged
            .iter()
            .find(|model| model.id == "gpt-5")
            .expect("hosted model should remain in the catalog");
        let prices = hosted
            .billing
            .as_ref()
            .and_then(|billing| billing.token_prices.as_ref())
            .expect("hosted billing metadata should be restored");
        assert_eq!(prices.input_price, Some(2.5));
        assert_eq!(prices.output_price, Some(15.0));
        assert!(merged.iter().any(|model| model.id == "ollama/qwen3"));
    }

    #[test]
    fn openai_documented_reasoning_options_reach_the_model_picker() {
        use crate::tui::{handle_key, App, ModelSelection, UiAction};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut profile = ProviderProfile::new("https://api.openai.com/v1");
        profile.wire_api = "responses".to_string();
        let mut config = ProviderConfigFile::new("OpenAI");
        config.providers.insert("OpenAI".to_string(), profile);
        let settings =
            ProviderSettings::new("OpenAI", "https://api.openai.com/v1", "responses", None)
                .unwrap();
        let registry =
            ProviderRegistry::from_model_ids(&settings, ["gpt-6-luna", "gpt-6.1-terra"]).unwrap();
        let mut models = models_from_session_catalog(vec![
            serde_json::json!({"id": "OpenAI/gpt-6-luna"}),
            serde_json::json!({"id": "OpenAI/gpt-6.1-terra"}),
        ])
        .unwrap();
        apply_documented_openai_model_metadata(&mut models, &registry, &config);

        for model in models {
            for arrow in [KeyCode::Left, KeyCode::Right] {
                let mut app = App::new(Some(model.id.clone()));
                app.set_models(vec![model.clone()]);
                handle_key(&mut app, KeyEvent::new(arrow, KeyModifiers::NONE));
                assert_eq!(
                    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                    UiAction::SwitchModel(ModelSelection {
                        model: model.id.clone(),
                        reasoning_effort: Some("low".to_string()),
                        context_tier: None,
                    })
                );

                app.set_models(vec![model.clone()]);
                for _ in 0..6 {
                    handle_key(&mut app, KeyEvent::new(arrow, KeyModifiers::NONE));
                }
                assert_eq!(
                    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                    UiAction::SwitchModel(ModelSelection {
                        model: model.id.clone(),
                        reasoning_effort: Some("none".to_string()),
                        context_tier: None,
                    })
                );
            }
        }
    }

    #[test]
    fn documented_openai_metadata_respects_provider_and_catalog_boundaries() {
        for (url, wire_api, model_id, registered, expected) in [
            (
                "https://api.openai.com/v1/",
                "responses",
                "gpt-6-luna",
                true,
                true,
            ),
            (
                "https://api.openai.com/v1",
                "responses",
                "gpt-6.1-terra",
                true,
                true,
            ),
            (
                "https://api.openai.com/v1",
                "completions",
                "gpt-6-luna",
                true,
                false,
            ),
            (
                "https://example.com/v1",
                "responses",
                "gpt-6-luna",
                true,
                false,
            ),
            (
                "https://api.openai.com/v1",
                "responses",
                "gpt-6-other",
                true,
                false,
            ),
            (
                "https://api.openai.com/v1",
                "responses",
                "gpt-6-luna",
                false,
                false,
            ),
        ] {
            let mut config = ProviderConfigFile::new("provider");
            let mut profile = ProviderProfile::new(url);
            profile.wire_api = wire_api.to_string();
            config.providers.insert("provider".to_string(), profile);
            let settings = ProviderSettings::new("provider", url, wire_api, None).unwrap();
            let registered_id = if registered {
                model_id
            } else {
                "another-model"
            };
            let registry = ProviderRegistry::from_model_ids(&settings, [registered_id]).unwrap();
            let mut models = models_from_session_catalog(vec![
                serde_json::json!({"id": format!("provider/{model_id}")}),
            ])
            .unwrap();

            apply_documented_openai_model_metadata(&mut models, &registry, &config);

            assert_eq!(
                models[0].supported_reasoning_efforts.is_some(),
                expected,
                "{url} {wire_api} {model_id} registered={registered}"
            );
            assert_eq!(
                models[0].default_reasoning_effort.as_deref(),
                expected.then_some("medium")
            );
        }
    }

    #[test]
    fn documented_openai_metadata_preserves_catalog_efforts_and_defaults() {
        let mut config = ProviderConfigFile::new("openai");
        let mut profile = ProviderProfile::new("https://api.openai.com/v1");
        profile.wire_api = "responses".to_string();
        config.providers.insert("openai".to_string(), profile);
        let settings =
            ProviderSettings::new("openai", "https://api.openai.com/v1", "responses", None)
                .unwrap();
        let registry =
            ProviderRegistry::from_model_ids(&settings, ["gpt-6-luna", "gpt-6.1-terra"]).unwrap();
        let mut models = models_from_session_catalog(vec![
            serde_json::json!({
                "id": "openai/gpt-6-luna",
                "supportedReasoningEfforts": ["high"],
                "defaultReasoningEffort": "high"
            }),
            serde_json::json!({
                "id": "openai/gpt-6.1-terra",
                "defaultReasoningEffort": "high"
            }),
        ])
        .unwrap();

        apply_documented_openai_model_metadata(&mut models, &registry, &config);

        assert_eq!(
            models[0].supported_reasoning_efforts.as_deref(),
            Some(&["high".to_string()][..])
        );
        assert_eq!(models[0].default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(models[1].default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            models[1].supported_reasoning_efforts.as_deref(),
            Some(&["low", "medium", "high", "xhigh", "max", "none"].map(str::to_string)[..])
        );
    }

    #[test]
    fn rejects_a_session_catalog_entry_without_an_id() {
        assert!(matches!(
            models_from_session_catalog(vec![serde_json::json!({"name": "missing"})]),
            Err(CatalogError::MissingModelId { index: 0 })
        ));
    }

    /// Binds a listener, immediately drops it, and returns its (now-closed) port so a connection
    /// attempt against it fails fast with "connection refused" instead of waiting out a timeout.
    fn unreachable_port() -> u16 {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("closed-port helper should bind");
        listener
            .local_addr()
            .expect("closed-port helper should have an address")
            .port()
    }

    fn unreachable_provider(name: &str) -> (String, ProviderProfile) {
        let port = unreachable_port();
        (
            name.to_string(),
            ProviderProfile::new(format!("http://127.0.0.1:{port}/v1")),
        )
    }

    /// A mock `/models` server that sleeps for `delay` before responding, so a test can tell
    /// concurrent discovery apart from serialized discovery by wall-clock time.
    fn delayed_mock_models_server(
        delay: std::time::Duration,
        body: &str,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("mock server should bind");
        let address = listener
            .local_addr()
            .expect("mock server address should be available");
        let body = body.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("mock server should accept");
            let mut buffer = [0_u8; 1024];
            let _ = stream.read(&mut buffer);
            std::thread::sleep(delay);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("mock response should be writable");
        });
        (format!("http://{address}"), handle)
    }

    #[tokio::test]
    async fn responses_profile_reaches_new_and_resumed_sessions_with_reasoning_and_tools() {
        let (base_url, server) = delayed_mock_models_server(
            std::time::Duration::ZERO,
            r#"{"data":[{"id":"gpt-test"}]}"#,
        );
        let yaml = format!(
            "default_provider: OpenAI\nproviders:\n  OpenAI:\n    base_url: {base_url}\n    wire_api: responses\n    default_model: OpenAI/gpt-test\n    default_reasoning_effort: high\n"
        );
        let config: ProviderConfigFile = serde_yaml::from_str(&yaml).expect("profile should parse");
        crate::provider_config::validate(&config).expect("profile should validate");

        let (registry, banners) = discover_provider_registry(&config.providers).await;
        server.join().expect("mock server should finish");
        assert!(banners.is_empty());
        let registry = registry.expect("provider should be discovered");
        let options = remembered_model_options(&config).expect("model options should be restored");
        validate_remembered_model(&options, &[], Some(&registry))
            .expect("discovered model should validate");

        let app_config = crate::config::AppConfig::try_parse_from(["picopilot"]).unwrap();
        let toolset = Toolset::lean();
        let mut session =
            app_config.session_config_with_registry_and_toolset(Some(&registry), toolset);
        session.model = options.model.clone();
        session.inference.reasoning_effort = options.reasoning_effort.clone();
        assert_eq!(
            session.inference.providers.as_ref().unwrap()[0]
                .wire_api
                .as_deref(),
            Some("responses")
        );
        assert_eq!(session.model.as_deref(), Some("OpenAI/gpt-test"));
        assert_eq!(session.inference.reasoning_effort.as_deref(), Some("high"));
        assert!(!session.tools.available_tools.as_ref().unwrap().is_empty());

        let mut resumed = apply_toolset(
            apply_provider_registry(
                ResumeSessionOptions::new(SessionId::from("session-1")),
                Some(&registry),
            ),
            toolset,
            std::path::Path::new("."),
        );
        apply_active_model_options(&mut resumed, &options);
        assert_eq!(
            resumed.inference.providers.as_ref().unwrap()[0]
                .wire_api
                .as_deref(),
            Some("responses")
        );
        assert_eq!(resumed.model.as_deref(), Some("OpenAI/gpt-test"));
        assert_eq!(resumed.inference.reasoning_effort.as_deref(), Some("high"));
        assert!(!resumed.tools.available_tools.as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn discovery_merges_successes_and_banners_every_failure_with_the_exact_message_shape() {
        let (openrouter_url, openrouter_handle) =
            delayed_mock_models_server(std::time::Duration::ZERO, r#"{"data":[{"id":"model-a"}]}"#);
        let mut providers = std::collections::BTreeMap::new();
        providers.insert(
            "openrouter".to_string(),
            ProviderProfile::new(openrouter_url),
        );
        let (ollama_name, ollama_profile) = unreachable_provider("ollama");
        providers.insert(ollama_name, ollama_profile);

        let (registry, banners) = discover_provider_registry(&providers).await;
        openrouter_handle.join().expect("mock server should finish");

        let registry = registry.expect("the one successful provider should populate a registry");
        assert_eq!(registry.qualified_model_ids(), vec!["openrouter/model-a"]);
        assert_eq!(banners.len(), 1);
        match &banners[0] {
            EventUpdate::Banner {
                severity,
                message,
                url,
            } => {
                assert_eq!(*severity, crate::events::BannerSeverity::Warning);
                assert!(
                    message.starts_with("provider 'ollama' is unreachable and was skipped: "),
                    "unexpected banner message: {message}"
                );
                assert!(url.is_none());
            }
            other => panic!("expected a Banner update, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn all_providers_failing_yields_an_empty_registry_not_a_startup_abort() {
        let mut providers = std::collections::BTreeMap::new();
        let (name_a, profile_a) = unreachable_provider("ollama");
        let (name_b, profile_b) = unreachable_provider("vllm");
        providers.insert(name_a, profile_a);
        providers.insert(name_b, profile_b);

        let (registry, banners) = discover_provider_registry(&providers).await;

        assert!(registry.is_none());
        assert_eq!(banners.len(), 2);
    }

    #[tokio::test]
    async fn no_configured_providers_yields_an_empty_registry_and_no_banners() {
        let providers = std::collections::BTreeMap::new();

        let (registry, banners) = discover_provider_registry(&providers).await;

        assert!(registry.is_none());
        assert!(banners.is_empty());
    }

    #[tokio::test]
    async fn discovery_runs_concurrently_not_serialized_per_provider() {
        // Generously sized so scheduling noise under a fully parallel `cargo test` run can't
        // push a genuinely-concurrent run over the threshold, while a serialized (3x) run still
        // clears it by a wide margin.
        let delay = std::time::Duration::from_millis(500);
        let (url_a, handle_a) = delayed_mock_models_server(delay, r#"{"data":[{"id":"model-a"}]}"#);
        let (url_b, handle_b) = delayed_mock_models_server(delay, r#"{"data":[{"id":"model-b"}]}"#);
        let (url_c, handle_c) = delayed_mock_models_server(delay, r#"{"data":[{"id":"model-c"}]}"#);
        let mut providers = std::collections::BTreeMap::new();
        providers.insert("a".to_string(), ProviderProfile::new(url_a));
        providers.insert("b".to_string(), ProviderProfile::new(url_b));
        providers.insert("c".to_string(), ProviderProfile::new(url_c));

        let started = std::time::Instant::now();
        let (registry, banners) = discover_provider_registry(&providers).await;
        let elapsed = started.elapsed();
        handle_a.join().unwrap();
        handle_b.join().unwrap();
        handle_c.join().unwrap();

        assert!(banners.is_empty());
        assert_eq!(
            registry
                .expect("all three should succeed")
                .providers()
                .len(),
            3
        );
        assert!(
            elapsed < delay * 2,
            "3 discoveries each delayed {delay:?} took {elapsed:?} — looks serialized, not concurrent"
        );
    }

    // -- persistence wiring (spec §5, ticket 5) --------------------------------------------------
    //
    // `AppRuntime::switch_model` and `persist_config()` themselves can't be unit-tested directly:
    // building an `AppRuntime` requires a live `copilot_sdk::Client`/session, which nothing
    // in this test module stands up. The logic that actually decides *what* gets persisted is
    // factored out into the plain functions below instead (`provider_owning_model`,
    // `apply_model_switch_to_config`), which are exercised here together with
    // `provider_config::save`/`load` to confirm the on-disk effect ticket 5 asks for.

    fn registry_with_one_model(provider: &str, model_id: &str) -> ProviderRegistry {
        let settings =
            ProviderSettings::new(provider, "http://localhost:11434/v1", "completions", None)
                .expect("valid settings");
        ProviderRegistry::from_model_ids(&settings, [model_id]).expect("non-empty model ids")
    }

    #[test]
    fn provider_owning_model_resolves_a_registry_qualified_id() {
        let registry = registry_with_one_model("ollama", "llama3");

        let provider = provider_owning_model("ollama/llama3", Some(&registry));

        assert_eq!(provider, "ollama");
    }

    #[test]
    fn provider_owning_model_falls_back_to_copilot_for_an_unqualified_id() {
        let registry = registry_with_one_model("ollama", "llama3");

        let provider = provider_owning_model("gpt-5", Some(&registry));

        assert_eq!(provider, "copilot");
    }

    #[test]
    fn provider_owning_model_falls_back_to_copilot_with_no_registry_at_all() {
        let provider = provider_owning_model("gpt-5", None);

        assert_eq!(provider, "copilot");
    }

    fn config_with_copilot_and_two_providers() -> ProviderConfigFile {
        let mut config = ProviderConfigFile::new("copilot");
        config.copilot = Some(CopilotDefaults {
            default_model: Some("gpt-4o".to_string()),
            default_reasoning_effort: Some("medium".to_string()),
            default_context_tier: Some("standard".to_string()),
        });
        let mut openrouter = ProviderProfile::new("https://openrouter.ai/api/v1");
        openrouter.default_model = Some("anthropic/claude-3.5-sonnet".to_string());
        config
            .providers
            .insert("openrouter".to_string(), openrouter);
        let ollama = ProviderProfile::new("http://localhost:11434/v1");
        config.providers.insert("ollama".to_string(), ollama);
        config
    }

    #[test]
    fn switching_model_under_copilot_updates_only_the_copilot_block() {
        let mut config = config_with_copilot_and_two_providers();
        let before_openrouter = config.providers["openrouter"].clone();
        let before_ollama = config.providers["ollama"].clone();

        apply_model_switch_to_config(
            &mut config,
            "copilot",
            "gpt-5",
            Some("high".to_string()),
            Some("long_context".to_string()),
        );

        assert_eq!(config.default_provider, "copilot");
        let copilot = config
            .copilot
            .expect("copilot defaults should still be present");
        assert_eq!(copilot.default_model.as_deref(), Some("gpt-5"));
        assert_eq!(copilot.default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            copilot.default_context_tier.as_deref(),
            Some("long_context")
        );
        assert_eq!(config.providers["openrouter"], before_openrouter);
        assert_eq!(config.providers["ollama"], before_ollama);
    }

    #[test]
    fn switching_model_under_a_named_provider_updates_only_that_providers_block() {
        let mut config = config_with_copilot_and_two_providers();
        let before_copilot = config.copilot.clone();
        let before_ollama = config.providers["ollama"].clone();

        apply_model_switch_to_config(
            &mut config,
            "openrouter",
            "openrouter/mistralai/mixtral-8x7b",
            None,
            None,
        );

        assert_eq!(config.default_provider, "openrouter");
        let openrouter = &config.providers["openrouter"];
        assert_eq!(
            openrouter.default_model.as_deref(),
            Some("openrouter/mistralai/mixtral-8x7b")
        );
        assert_eq!(openrouter.default_reasoning_effort, None);
        assert_eq!(openrouter.default_context_tier, None);
        assert_eq!(config.copilot, before_copilot);
        assert_eq!(config.providers["ollama"], before_ollama);
    }

    #[test]
    fn switching_provider_updates_only_default_provider_when_no_model_state_is_provided_for_it() {
        // Exercises the "Ctrl+P picker's provider-changing path" half of ticket 5's scope: in this
        // codebase, switching to a model owned by a different provider *is* what changes
        // `default_provider` (spec §3.5) — there is no separate function for it.
        let mut config = config_with_copilot_and_two_providers();

        apply_model_switch_to_config(&mut config, "ollama", "ollama/llama3", None, None);

        assert_eq!(config.default_provider, "ollama");
        assert_eq!(
            config.providers["ollama"].default_model.as_deref(),
            Some("ollama/llama3")
        );
    }

    // -- reading remembered defaults back at startup (bugfix: nothing previously consulted what
    // ticket 5's `apply_model_switch_to_config`/`persist_model_switch` write) ------------------

    fn sample_model(id: &str) -> copilot_sdk::types::Model {
        copilot_sdk::types::Model {
            capabilities: copilot_sdk::types::ModelCapabilities::default(),
            id: id.to_string(),
            name: id.to_string(),
            supported_reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
            supported_context_tiers: Some(vec!["default".to_string(), "long_context".to_string()]),
            ..Default::default()
        }
    }

    #[test]
    fn remembered_model_options_reads_the_copilot_block_when_it_is_the_default_provider() {
        let config = config_with_copilot_and_two_providers();

        let options =
            remembered_model_options(&config).expect("copilot block has a remembered model");

        assert_eq!(options.model.as_deref(), Some("gpt-4o"));
        assert_eq!(options.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(options.context_tier.as_deref(), Some("standard"));
    }

    #[test]
    fn remembered_model_options_reads_a_named_providers_block_when_it_is_the_default() {
        let mut config = config_with_copilot_and_two_providers();
        config.default_provider = "openrouter".to_string();

        let options =
            remembered_model_options(&config).expect("openrouter block has a remembered model");

        assert_eq!(
            options.model.as_deref(),
            Some("anthropic/claude-3.5-sonnet")
        );
        assert_eq!(options.reasoning_effort, None);
        assert_eq!(options.context_tier, None);
    }

    #[test]
    fn remembered_model_options_is_none_without_a_remembered_default_model() {
        let mut config = config_with_copilot_and_two_providers();
        config.default_provider = "ollama".to_string();

        assert!(remembered_model_options(&config).is_none());
    }

    #[test]
    fn switching_model_under_copilot_then_a_fresh_startup_picks_it_back_up() {
        // Simulates ticket 5's persist (`apply_model_switch_to_config` + `provider_config::save`)
        // followed by what a fresh `connect_inner`-equivalent startup does: `load` the file back
        // and resolve `remembered_model_options` from it, with no `AppRuntime`/live SDK client
        // involved, matching how ticket 5's own tests avoided needing one.
        let directory = std::env::temp_dir().join(format!(
            "picopilot-runtime-remembered-copilot-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.yaml");

        let mut config = config_with_copilot_and_two_providers();
        apply_model_switch_to_config(
            &mut config,
            "copilot",
            "gpt-5",
            Some("high".to_string()),
            Some("long_context".to_string()),
        );
        crate::provider_config::save(&path, &config).expect("persist should succeed");

        let restarted = crate::provider_config::load(&path).unwrap().unwrap();
        let options =
            remembered_model_options(&restarted).expect("a fresh startup should see the switch");

        assert_eq!(options.model.as_deref(), Some("gpt-5"));
        assert_eq!(options.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(options.context_tier.as_deref(), Some("long_context"));
        validate_remembered_model(&options, &[sample_model("gpt-5")], None)
            .expect("the remembered model should validate against the resolved catalog");

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn switching_model_under_a_named_provider_then_a_fresh_startup_picks_it_back_up() {
        let directory = std::env::temp_dir().join(format!(
            "picopilot-runtime-remembered-provider-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.yaml");

        let mut config = config_with_copilot_and_two_providers();
        apply_model_switch_to_config(&mut config, "ollama", "ollama/llama3", None, None);
        crate::provider_config::save(&path, &config).expect("persist should succeed");

        let restarted = crate::provider_config::load(&path).unwrap().unwrap();
        assert_eq!(restarted.default_provider, "ollama");
        let options =
            remembered_model_options(&restarted).expect("a fresh startup should see the switch");

        assert_eq!(options.model.as_deref(), Some("ollama/llama3"));
        assert_eq!(options.reasoning_effort, None);
        assert_eq!(options.context_tier, None);

        let registry = registry_with_one_model("ollama", "llama3");
        validate_remembered_model(&options, &[], Some(&registry))
            .expect("a registry-owned remembered model should validate by id alone");

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn validate_remembered_model_accepts_no_remembered_model() {
        validate_remembered_model(&ActiveModelOptions::default(), &[], None)
            .expect("nothing remembered should trivially validate");
    }

    #[test]
    fn validate_remembered_model_rejects_a_stale_model_id() {
        let options = ActiveModelOptions {
            model: Some("gpt-4-turbo-preview".to_string()),
            reasoning_effort: None,
            context_tier: None,
        };

        let error = validate_remembered_model(&options, &[sample_model("gpt-5")], None)
            .expect_err("a model no longer in the catalog should be rejected");

        assert!(matches!(
            error,
            RememberedModelError::ModelNotFound { model, available }
                if model == "gpt-4-turbo-preview" && available == vec!["gpt-5".to_string()]
        ));
    }

    #[test]
    fn validate_remembered_model_rejects_an_unsupported_reasoning_effort() {
        let options = ActiveModelOptions {
            model: Some("gpt-5".to_string()),
            reasoning_effort: Some("medium".to_string()),
            context_tier: None,
        };

        let error = validate_remembered_model(&options, &[sample_model("gpt-5")], None)
            .expect_err("an effort the model no longer supports should be rejected");

        assert!(matches!(
            error,
            RememberedModelError::ReasoningEffortNotSupported { model, effort, .. }
                if model == "gpt-5" && effort == "medium"
        ));
    }

    #[test]
    fn validate_remembered_model_rejects_an_unsupported_context_tier() {
        let options = ActiveModelOptions {
            model: Some("gpt-5".to_string()),
            reasoning_effort: None,
            context_tier: Some("extra_long".to_string()),
        };

        let error = validate_remembered_model(&options, &[sample_model("gpt-5")], None)
            .expect_err("a tier the model no longer supports should be rejected");

        assert!(matches!(
            error,
            RememberedModelError::ContextTierNotSupported { model, tier, .. }
                if model == "gpt-5" && tier == "extra_long"
        ));
    }

    #[test]
    fn validate_remembered_model_skips_capability_checks_for_registry_owned_models() {
        // `ProviderModelConfig` carries no reasoning-effort/context-tier metadata, so a
        // provider-owned remembered model can only be checked for existence — matching
        // `switch_model`, which likewise never validates those for local models today.
        let registry = registry_with_one_model("ollama", "llama3");
        let options = ActiveModelOptions {
            model: Some("ollama/llama3".to_string()),
            reasoning_effort: Some("anything".to_string()),
            context_tier: Some("anything".to_string()),
        };

        validate_remembered_model(&options, &[], Some(&registry))
            .expect("existence in the registry should be sufficient for a provider-owned model");
    }

    #[test]
    fn last_write_wins_with_no_locking_between_two_sequential_persists() {
        // Spec §5.3: no locking, no mtime check — this is accepted behavior for a single-user
        // local alpha tool, not an oversight. Two sequential saves to the same path must both
        // succeed, and the second's content is what a subsequent load sees.
        let directory = std::env::temp_dir().join(format!(
            "picopilot-runtime-persist-last-write-wins-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.yaml");

        let mut first = config_with_copilot_and_two_providers();
        apply_model_switch_to_config(&mut first, "copilot", "gpt-4o", None, None);
        crate::provider_config::save(&path, &first).expect("first persist should succeed");

        let mut second = config_with_copilot_and_two_providers();
        apply_model_switch_to_config(&mut second, "ollama", "ollama/llama3", None, None);
        crate::provider_config::save(&path, &second).expect("second persist should succeed");

        let loaded = crate::provider_config::load(&path).unwrap().unwrap();
        assert_eq!(loaded.default_provider, "ollama");
        assert_eq!(
            loaded.providers["ollama"].default_model.as_deref(),
            Some("ollama/llama3")
        );

        let _ = std::fs::remove_dir_all(&directory);
    }
}

#[derive(Debug)]
pub enum ResumeError {
    Session(SdkError),
    MissingSession {
        session_id: SessionId,
    },
    IdentityMismatch {
        expected: SessionId,
        actual: SessionId,
        expected_start_time: Option<String>,
        actual_start_time: Option<String>,
    },
}

impl fmt::Display for ResumeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => write!(formatter, "could not resume session: {error}"),
            Self::MissingSession { session_id } => {
                write!(formatter, "session '{session_id}' could not be found")
            }
            Self::IdentityMismatch {
                expected,
                actual,
                expected_start_time,
                actual_start_time,
            } => write!(
                formatter,
                "resume returned session '{actual}' instead of requested session '{expected}' (start time expected {expected_start_time:?}, actual {actual_start_time:?})"
            ),
        }
    }
}

impl std::error::Error for ResumeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Session(error) => Some(error),
            Self::MissingSession { .. } | Self::IdentityMismatch { .. } => None,
        }
    }
}

impl ResumeError {
    pub fn is_transport_failure(&self) -> bool {
        matches!(self, Self::Session(error) if error.is_transport_failure())
    }
}

#[derive(Debug)]
pub enum ToolsetChangeError {
    Replace(SdkError),
    Resume(ResumeError),
    Rollback {
        apply: ResumeError,
        rollback: ResumeError,
    },
}

impl fmt::Display for ToolsetChangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Replace(error) => write!(formatter, "could not apply tool selection: {error}"),
            Self::Resume(error) => write!(formatter, "could not apply tool selection: {error}"),
            Self::Rollback { apply, rollback } => write!(
                formatter,
                "could not apply tool selection: {apply}; restoring the previous selection also failed: {rollback}"
            ),
        }
    }
}

impl std::error::Error for ToolsetChangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Replace(error) => Some(error),
            Self::Resume(error) => Some(error),
            Self::Rollback { apply, .. } => Some(apply),
        }
    }
}

impl ToolsetChangeError {
    pub fn is_transport_failure(&self) -> bool {
        match self {
            Self::Replace(error) => error.is_transport_failure(),
            Self::Resume(error) => error.is_transport_failure(),
            Self::Rollback { apply, rollback } => {
                apply.is_transport_failure() || rollback.is_transport_failure()
            }
        }
    }
}

#[derive(Debug)]
pub enum SkillChangeError {
    Replace(SdkError),
    Resume(ResumeError),
    Rollback {
        apply: ResumeError,
        rollback: ResumeError,
    },
}

impl fmt::Display for SkillChangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Replace(error) => write!(formatter, "could not apply skill selection: {error}"),
            Self::Resume(error) => write!(formatter, "could not apply skill selection: {error}"),
            Self::Rollback { apply, rollback } => write!(
                formatter,
                "could not apply skill selection: {apply}; restoring the previous selection also failed: {rollback}"
            ),
        }
    }
}

impl std::error::Error for SkillChangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Replace(error) => Some(error),
            Self::Resume(error) => Some(error),
            Self::Rollback { apply, .. } => Some(apply),
        }
    }
}

impl SkillChangeError {
    pub fn is_transport_failure(&self) -> bool {
        match self {
            Self::Replace(error) => error.is_transport_failure(),
            Self::Resume(error) => error.is_transport_failure(),
            Self::Rollback { apply, rollback } => {
                apply.is_transport_failure() || rollback.is_transport_failure()
            }
        }
    }
}

#[derive(Debug)]
pub enum ModelSwitchError {
    Session(SdkError),
    Toolset(ToolsetChangeError),
}

impl fmt::Display for ModelSwitchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => write!(formatter, "could not switch model: {error}"),
            Self::Toolset(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ModelSwitchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Session(error) => Some(error),
            Self::Toolset(error) => Some(error),
        }
    }
}

impl ModelSwitchError {
    pub fn is_transport_failure(&self) -> bool {
        match self {
            Self::Session(error) => error.is_transport_failure(),
            Self::Toolset(error) => error.is_transport_failure(),
        }
    }
}

#[derive(Debug)]
pub enum RecoveryError {
    Client(SdkError),
    Resume(ResumeError),
    Notify(SdkError),
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(error) => write!(formatter, "could not restart Copilot: {error}"),
            Self::Resume(error) => write!(formatter, "could not reconnect session: {error}"),
            Self::Notify(error) => {
                write!(formatter, "could not notify the resumed agent: {error}")
            }
        }
    }
}

impl std::error::Error for RecoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Client(error) => Some(error),
            Self::Resume(error) => Some(error),
            Self::Notify(error) => Some(error),
        }
    }
}

fn verify_session_identity(
    expected: &SessionIdentity,
    actual: &SessionIdentity,
) -> Result<(), ResumeError> {
    let start_time_mismatch =
        expected.start_time.is_some() && expected.start_time != actual.start_time;
    if expected.session_id != actual.session_id || start_time_mismatch {
        return Err(ResumeError::IdentityMismatch {
            expected: expected.session_id.clone(),
            actual: actual.session_id.clone(),
            expected_start_time: expected.start_time.clone(),
            actual_start_time: actual.start_time.clone(),
        });
    }
    Ok(())
}

pub fn recovery_backoff(attempt: usize) -> Duration {
    let exponent = attempt.saturating_sub(1).min(2);
    Duration::from_millis(250 * (1_u64 << exponent))
}

impl AppRuntime {
    pub fn has_conversation_history(&self) -> bool {
        self.conversation_has_history
    }

    /// The skills a new or resumed conversation starts with (`--skills` enables them all).
    fn initial_skill_selection(&self) -> SkillSelection {
        SkillSelection::initial(&self.skill_catalog, self.startup_config.skills)
    }

    pub fn mark_conversation_started(&mut self) {
        self.conversation_has_history = true;
    }

    pub async fn new_conversation(&mut self) -> Result<(), SdkError> {
        let toolset = self.active_toolset;
        let provenance = self.toolset_provenance;
        let model_options = self.active_model_options.clone();

        let skill_selection = self.initial_skill_selection();
        self.replace_empty_session(toolset, provenance, model_options, skill_selection)
            .await?;
        self.conversation_has_history = false;
        Ok(())
    }

    pub fn is_local_model(&self, model: &str) -> bool {
        self.provider_registry.as_ref().is_some_and(|registry| {
            registry
                .qualified_model_ids()
                .iter()
                .any(|candidate| candidate == model)
        })
    }

    pub fn is_hosted_model(&self, model: &str) -> bool {
        !self.is_local_model(model) && self.models.iter().any(|candidate| candidate.id == model)
    }

    pub fn set_active_model_options(
        &mut self,
        model: String,
        reasoning_effort: Option<String>,
        context_tier: Option<String>,
    ) {
        self.active_model_options = ActiveModelOptions {
            model: Some(model),
            reasoning_effort,
            context_tier,
        };
    }

    pub async fn set_toolset(&mut self, toolset: Toolset) -> Result<(), ToolsetChangeError> {
        self.reconnect_toolset(toolset, ToolsetProvenance::User)
            .await
    }

    pub async fn set_skills(&mut self, selection: SkillSelection) -> Result<(), SkillChangeError> {
        self.reconnect_skills(selection).await
    }

    pub async fn switch_model(
        &mut self,
        model: String,
        options: Option<SetModelOptions>,
        reasoning_effort: Option<String>,
        context_tier: Option<String>,
    ) -> Result<(), ModelSwitchError> {
        self.session
            .set_model(&model, options)
            .await
            .map_err(ModelSwitchError::Session)?;
        self.active_model_options = ActiveModelOptions {
            model: Some(model.clone()),
            reasoning_effort,
            context_tier,
        };
        self.persist_model_switch(&model);
        Ok(())
    }

    /// Persists the effect of a successful `switch_model` (spec §5.5): updates
    /// `default_provider` plus the switched-to provider's `default_model`/
    /// `default_reasoning_effort`/`default_context_tier` in the in-memory config, then writes it
    /// out. This is also "the Ctrl+P picker's provider-changing path" spec §5.5 calls out
    /// separately — in this codebase there is no separate function for it, since switching to a
    /// model owned by a different provider is exactly what changes `default_provider` (spec
    /// §3.5). Called only after the live model switch itself already succeeded; a failure to
    /// persist is logged, not propagated — the in-session switch stands either way.
    fn persist_model_switch(&mut self, model: &str) {
        let provider = provider_owning_model(model, self.provider_registry.as_ref());
        let reasoning_effort = self.active_model_options.reasoning_effort.clone();
        let context_tier = self.active_model_options.context_tier.clone();
        apply_model_switch_to_config(
            &mut self.provider_config,
            &provider,
            model,
            reasoning_effort,
            context_tier,
        );
        if let Err(error) = self.persist_config() {
            eprintln!("picopilot: warning: could not save config.yaml: {error}");
        }
    }

    /// Full read-modify-write, write-to-temp-then-rename save of `self.provider_config` to
    /// `self.provider_config_path` (spec §5.1-§5.2 and §5.4 — always a full re-serialize, never
    /// targeted patching, so hand-edited comments/formatting are not preserved). No locking, no
    /// mtime check (spec §5.3): if a second picopilot process writes the same file concurrently,
    /// whichever write lands on disk last wins outright. That is accepted behavior for a
    /// single-user local alpha tool, not an oversight.
    fn persist_config(&self) -> Result<(), ProviderConfigError> {
        provider_config::save(&self.provider_config_path, &self.provider_config)
    }

    async fn reconnect_toolset(
        &mut self,
        toolset: Toolset,
        provenance: ToolsetProvenance,
    ) -> Result<(), ToolsetChangeError> {
        let previous_toolset = self.active_toolset;
        if previous_toolset == toolset {
            self.toolset_provenance = provenance;
            return Ok(());
        }

        if toolset_transition(self.conversation_has_history) == ToolsetTransition::ReplaceEmpty {
            return self
                .replace_empty_session(
                    toolset,
                    provenance,
                    self.active_model_options.clone(),
                    self.active_skill_selection.clone(),
                )
                .await
                .map_err(ToolsetChangeError::Replace);
        }

        let expected = SessionIdentity {
            session_id: self.session.id().clone(),
            start_time: self.session_start_time.clone(),
        };
        self.session
            .disconnect()
            .await
            .map_err(|error| ToolsetChangeError::Resume(ResumeError::Session(error)))?;

        let candidate = self
            .resume_on_client(
                &self.client,
                expected.clone(),
                toolset,
                Some(&self.active_model_options),
                &self.active_skill_selection,
            )
            .await;
        match candidate {
            Ok((session, start_time)) => {
                self.session = session;
                self.session_start_time = start_time;
                self.active_toolset = toolset;
                self.toolset_provenance = provenance;
                Ok(())
            }
            Err(apply_error) => match self
                .resume_on_client(
                    &self.client,
                    expected,
                    previous_toolset,
                    Some(&self.active_model_options),
                    &self.active_skill_selection,
                )
                .await
            {
                Ok((session, start_time)) => {
                    self.session = session;
                    self.session_start_time = start_time;
                    Err(ToolsetChangeError::Resume(apply_error))
                }
                Err(rollback_error) => Err(ToolsetChangeError::Rollback {
                    apply: apply_error,
                    rollback: rollback_error,
                }),
            },
        }
    }

    async fn reconnect_skills(
        &mut self,
        selection: SkillSelection,
    ) -> Result<(), SkillChangeError> {
        let previous_selection = self.active_skill_selection.clone();
        if previous_selection == selection {
            return Ok(());
        }

        if toolset_transition(self.conversation_has_history) == ToolsetTransition::ReplaceEmpty {
            return self
                .replace_empty_session(
                    self.active_toolset,
                    self.toolset_provenance,
                    self.active_model_options.clone(),
                    selection,
                )
                .await
                .map_err(SkillChangeError::Replace);
        }

        let expected = SessionIdentity {
            session_id: self.session.id().clone(),
            start_time: self.session_start_time.clone(),
        };
        self.session
            .disconnect()
            .await
            .map_err(|error| SkillChangeError::Resume(ResumeError::Session(error)))?;

        let candidate = self
            .resume_on_client(
                &self.client,
                expected.clone(),
                self.active_toolset,
                Some(&self.active_model_options),
                &selection,
            )
            .await;
        match candidate {
            Ok((session, start_time)) => {
                self.session = session;
                self.session_start_time = start_time;
                self.active_skill_selection = selection;
                Ok(())
            }
            Err(apply_error) => match self
                .resume_on_client(
                    &self.client,
                    expected,
                    self.active_toolset,
                    Some(&self.active_model_options),
                    &previous_selection,
                )
                .await
            {
                Ok((session, start_time)) => {
                    self.session = session;
                    self.session_start_time = start_time;
                    Err(SkillChangeError::Resume(apply_error))
                }
                Err(rollback_error) => Err(SkillChangeError::Rollback {
                    apply: apply_error,
                    rollback: rollback_error,
                }),
            },
        }
    }

    async fn replace_empty_session(
        &mut self,
        toolset: Toolset,
        provenance: ToolsetProvenance,
        model_options: ActiveModelOptions,
        skill_selection: SkillSelection,
    ) -> Result<(), SdkError> {
        let config = self
            .startup_config
            .session_config_in_with_registry_and_toolset(
                &self.working_directory,
                self.provider_registry.as_ref(),
                toolset,
            )
            .with_permissions(|permissions| {
                permissions.with_on_request(self.permission_handler.clone())
            });
        let mut config = with_claude_extras!(config, &self.extras());
        skill_selection.apply_session_config(&self.skill_catalog, &mut config);
        config.model = model_options.model.clone();
        config.inference.reasoning_effort = model_options.reasoning_effort.clone();
        config.inference.context_tier = model_options.context_tier.clone();

        let candidate = self.client.create_session(config).await?;
        let candidate_start_time = match self.client.get_session_metadata(candidate.id()).await {
            Ok(metadata) => metadata.map(|metadata| metadata.start_time),
            Err(error) => {
                let _ = candidate.disconnect().await;
                return Err(error);
            }
        };
        if let Err(error) = self.session.disconnect().await {
            let _ = candidate.disconnect().await;
            return Err(error);
        }

        self.session = candidate;
        self.session_start_time = candidate_start_time;
        self.active_model_options = model_options;
        self.active_toolset = toolset;
        self.toolset_provenance = provenance;
        self.active_skill_selection = skill_selection;
        Ok(())
    }

    pub async fn resume(
        &mut self,
        session_id: SessionId,
    ) -> Result<Vec<SessionEvent>, ResumeError> {
        let expected_start_time = if self.session.id() == session_id {
            self.session_start_time.clone()
        } else {
            Some(
                self.client
                    .get_session_metadata(&session_id)
                    .await
                    .map_err(ResumeError::Session)?
                    .ok_or_else(|| ResumeError::MissingSession {
                        session_id: session_id.clone(),
                    })?
                    .start_time,
            )
        };

        self.session
            .disconnect()
            .await
            .map_err(ResumeError::Session)?;

        let skill_selection = self.initial_skill_selection();
        let expected = SessionIdentity {
            session_id,
            start_time: expected_start_time,
        };
        let (resumed, actual_start_time) = self
            .resume_on_client(
                &self.client,
                expected,
                Toolset::lean(),
                None,
                &skill_selection,
            )
            .await?;

        let history = match resumed.get_events().await {
            Ok(history) => history,
            Err(error) => {
                let _ = resumed.disconnect().await;
                return Err(ResumeError::Session(error));
            }
        };
        let usage_model = resumed
            .rpc()
            .usage()
            .get_metrics()
            .await
            .ok()
            .and_then(|metrics| metrics.current_model);
        let model = restored_model(usage_model, &history);

        self.session = resumed;
        self.session_start_time = actual_start_time;
        self.active_toolset = Toolset::lean();
        self.toolset_provenance = ToolsetProvenance::Default;
        self.active_model_options = ActiveModelOptions {
            model,
            reasoning_effort: None,
            context_tier: None,
        };
        self.active_skill_selection = skill_selection;
        self.conversation_has_history = true;

        Ok(history)
    }

    fn extras(&self) -> ClaudeExtras {
        ClaudeExtras {
            working_directory: self.working_directory.clone(),
            mcp_config: self.startup_config.mcp_config.clone(),
            hooks: self.claude_hooks.clone(),
            runtime_compaction_threshold: self.runtime_compaction_threshold,
            enabled_mcp_servers: self.enabled_mcp_servers.clone(),
        }
    }

    /// MCP servers from Claude config files and `--mcp-config`.
    pub fn mcp_servers(
        &self,
    ) -> copilot_sdk::IndexMap<String, copilot_sdk::types::McpServerConfig> {
        self.extras().all_mcp_servers()
    }

    /// Whether the named MCP server's tools are offered to the model.
    pub fn mcp_server_enabled(&self, name: &str) -> bool {
        self.extras().mcp_servers().contains_key(name)
    }

    /// `/mcp enable|disable NAME`: turns a server from Claude config files on or off for this
    /// conversation. Servers from `--mcp-config` are always on.
    pub async fn set_mcp_server(&mut self, name: &str, enabled: bool) -> Result<(), String> {
        if !self.mcp_servers().contains_key(name) {
            return Err(format!("no MCP server named '{name}'"));
        }
        if crate::settings::mcp_config_servers(&self.startup_config.mcp_config).contains_key(name) {
            return Err(format!("'{name}' comes from --mcp-config and is always on"));
        }
        let changed = if enabled {
            self.enabled_mcp_servers.insert(name.to_string())
        } else {
            self.enabled_mcp_servers.remove(name)
        };
        if changed {
            self.reload_session().await?;
        }
        Ok(())
    }

    /// Re-applies the session options (directories, MCP servers) to the current conversation.
    async fn reload_session(&mut self) -> Result<(), String> {
        if self.conversation_has_history {
            let toolset = self.active_toolset;
            let provenance = self.toolset_provenance;
            // Same toolset forces no change; reconnect through the empty-toolset round trip.
            self.reconnect_toolset(Toolset::empty(), provenance)
                .await
                .map_err(|error| error.to_string())?;
            self.reconnect_toolset(toolset, provenance)
                .await
                .map_err(|error| error.to_string())
        } else {
            self.new_conversation()
                .await
                .map_err(|error| error.to_string())
        }
    }

    /// `/logout`: removes the current Copilot sign-in from the keychain and persisted state.
    pub async fn logout(&self) -> Result<String, String> {
        let account = self.client.rpc().account();
        let current = account
            .get_current_auth()
            .await
            .map_err(|e| e.to_string())?;
        let auth_info = current.auth_info.ok_or("not signed in")?;
        let request = copilot_sdk::rpc::AccountLogoutRequest {
            auth_info: Some(auth_info),
            ..Default::default()
        };
        let result = account.logout(request).await.map_err(|e| e.to_string())?;
        Ok(if result.has_more_users {
            "Signed out. Other Copilot accounts remain signed in.".into()
        } else {
            "Signed out of Copilot. Use /login to sign in again.".into()
        })
    }

    /// Whether the Copilot runtime's folder-trust store trusts the project directory.
    pub async fn folder_trusted(&self) -> bool {
        let params = copilot_sdk::rpc::FolderTrustCheckParams {
            path: self.working_directory.to_string_lossy().into_owned(),
        };
        self.session
            .rpc()
            .permissions()
            .folder_trust()
            .is_trusted(params)
            .await
            .is_ok_and(|result| result.trusted)
    }

    pub async fn trust_folder(&self) -> Result<(), SdkError> {
        let params = copilot_sdk::rpc::FolderTrustAddParams {
            path: self.working_directory.to_string_lossy().into_owned(),
        };
        self.session
            .rpc()
            .permissions()
            .folder_trust()
            .add_trusted(params)
            .await
            .map(|_| ())
    }

    /// Text of the latest top-level assistant message (`/copy`).
    pub async fn last_response(&self) -> Option<String> {
        use copilot_sdk::session_events::AssistantMessageData;
        let events = self.session.get_events().await.ok()?;
        events.iter().rev().find_map(|event| {
            (event.event_type == "assistant.message" && event.agent_id.is_none())
                .then(|| event.typed_data::<AssistantMessageData>())
                .flatten()
                .map(|data| data.content)
                .filter(|content| !content.trim().is_empty())
        })
    }

    /// `/add-dir`: grants access to another directory and reconnects the session with it.
    pub async fn add_directory(&mut self, directory: &Path) -> Result<PathBuf, String> {
        let directory = self.working_directory.join(directory);
        let directory = directory
            .canonicalize()
            .map_err(|error| error.to_string())?;
        if !directory.is_dir() {
            return Err(format!("{} is not a directory", directory.display()));
        }
        crate::permissions::add_root(directory.clone());
        self.reload_session().await?;
        Ok(directory)
    }

    /// `/permissions`: the mode and the active Claude-style rules.
    pub fn permission_summary(&self) -> Vec<String> {
        let mode = if self.startup_config.approves_everything() {
            "bypassPermissions"
        } else {
            "default (project reads/edits automatic; shell, task, MCP, outside writes ask)"
        };
        let mut lines = vec![format!("Mode: {mode}")];
        let rules = self
            .startup_config
            .permission_rules(&self.working_directory)
            .describe();
        if rules.is_empty() {
            lines
                .push("No rules (settings permissions, --allowedTools, --disallowedTools).".into());
        }
        lines.extend(rules);
        lines
    }

    /// `/export`: writes the conversation's user and assistant messages as Markdown.
    pub async fn export(&self, path: &Path) -> Result<PathBuf, String> {
        use copilot_sdk::session_events::{AssistantMessageData, UserMessageData};
        let events = self.session.get_events().await.map_err(|e| e.to_string())?;
        let mut text = String::new();
        for event in events.iter().filter(|event| event.agent_id.is_none()) {
            let (role, content) = match event.event_type.as_str() {
                "user.message" => match event.typed_data::<UserMessageData>() {
                    Some(data) => ("User", data.content),
                    None => continue,
                },
                "assistant.message" => match event.typed_data::<AssistantMessageData>() {
                    Some(data) if !data.content.trim().is_empty() => ("Assistant", data.content),
                    _ => continue,
                },
                _ => continue,
            };
            text.push_str(&format!("## {role}\n\n{}\n\n", content.trim()));
        }
        let path = self.working_directory.join(path);
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// Fires a Claude `Notification` hook in the background.
    pub fn notify(&self, kind: &'static str, message: String) {
        if let Some(hooks) = self.claude_hooks.clone() {
            let session_id = self.session.id().to_string();
            tokio::spawn(async move { hooks.notify(&session_id, kind, &message).await });
        }
    }

    /// Switches the runtime's plan mode (read-only planning) on or off.
    pub async fn set_plan_mode(&self, on: bool) -> Result<(), SdkError> {
        use copilot_sdk::session_events::SessionMode;
        let mode = if on {
            SessionMode::Plan
        } else {
            SessionMode::Interactive
        };
        self.session
            .rpc()
            .mode()
            .set(copilot_sdk::rpc::ModeSetRequest {
                mode,
                ..Default::default()
            })
            .await
            .map(|_| ())
    }

    /// Most recently modified earlier session in this working directory (`--continue`).
    pub async fn latest_session_id(&self) -> Result<Option<SessionId>, SdkError> {
        let filter = copilot_sdk::types::SessionListFilter {
            working_directory: Some(self.working_directory.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut sessions = self.client.list_sessions(Some(filter)).await?;
        sessions.retain(|session| session.session_id != *self.session.id());
        sessions.sort_by(|a, b| b.modified_time.cmp(&a.modified_time));
        Ok(sessions
            .into_iter()
            .next()
            .map(|session| session.session_id))
    }

    pub async fn recover_transport(&mut self) -> Result<(), RecoveryError> {
        let expected = SessionIdentity {
            session_id: self.session.id().clone(),
            start_time: self.session_start_time.clone(),
        };
        self.session.stop_event_loop().await;
        self.client.force_stop();

        let replacement = Client::start(self.client_options())
            .await
            .map_err(RecoveryError::Client)?;
        let (resumed, actual_start_time) = self
            .resume_on_client(
                &replacement,
                expected,
                self.active_toolset,
                Some(&self.active_model_options),
                &self.active_skill_selection,
            )
            .await
            .map_err(RecoveryError::Resume)?;
        resumed
            .send(recovery_message())
            .await
            .map_err(RecoveryError::Notify)?;

        let _old_client = std::mem::replace(&mut self.client, replacement);
        self.session = resumed;
        self.session_start_time = actual_start_time;
        Ok(())
    }

    async fn resume_on_client(
        &self,
        client: &Client,
        expected: SessionIdentity,
        toolset: Toolset,
        model_options: Option<&ActiveModelOptions>,
        skill_selection: &SkillSelection,
    ) -> Result<(copilot_sdk::session::Session, Option<String>), ResumeError> {
        let resumed = client
            .resume_session(self.resume_config(
                expected.session_id.clone(),
                toolset,
                model_options,
                skill_selection,
            ))
            .await
            .map_err(ResumeError::Session)?;
        let actual_start_time = match client.get_session_metadata(resumed.id()).await {
            Ok(metadata) => metadata.map(|metadata| metadata.start_time),
            Err(error) => {
                let _ = resumed.disconnect().await;
                return Err(ResumeError::Session(error));
            }
        };
        let actual = SessionIdentity {
            session_id: resumed.id().clone(),
            start_time: actual_start_time.clone(),
        };
        if let Err(error) = verify_session_identity(&expected, &actual) {
            let _ = resumed.disconnect().await;
            return Err(error);
        }
        Ok((resumed, actual_start_time))
    }

    fn client_options(&self) -> ClientOptions {
        self.startup_config
            .client_options_in(&self.working_directory)
    }

    fn resume_config(
        &self,
        session_id: SessionId,
        toolset: Toolset,
        model_options: Option<&ActiveModelOptions>,
        skill_selection: &SkillSelection,
    ) -> ResumeSessionOptions {
        let mut config = self.base_resume_config(session_id, toolset, skill_selection);
        apply_optional_active_model_options(&mut config, model_options);
        config
    }

    fn base_resume_config(
        &self,
        session_id: SessionId,
        toolset: Toolset,
        skill_selection: &SkillSelection,
    ) -> ResumeSessionOptions {
        let config = ResumeSessionOptions::new(session_id)
            .with_client_name("picopilot")
            .with_events(|events| events.with_streaming(true))
            .with_working_directory(self.working_directory.clone())
            .with_permissions(|permissions| {
                permissions.with_on_request(self.permission_handler.clone())
            })
            .with_system_message(crate::config::system_message_config_with(Some(
                &self.startup_config.system_prompt(&self.working_directory),
            )))
            .with_suppress_resume_event(true);
        let config = apply_provider_registry(
            apply_toolset(config, toolset, &self.working_directory),
            self.provider_registry.as_ref(),
        );
        let mut config = with_claude_extras!(config, &self.extras());
        crate::agents::configure_resume(&mut config);
        skill_selection.apply_resume_config(&self.skill_catalog, &mut config);
        config
    }
}

#[derive(Debug)]
pub enum StartupError {
    CurrentDirectory(std::io::Error),
    Client(SdkError),
    Session(SdkError),
    SessionCatalog(SdkError),
    InvalidSessionCatalog(CatalogError),
    StaleRememberedModel(RememberedModelError),
}

impl fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentDirectory(error) => {
                write!(
                    formatter,
                    "could not determine the working directory: {error}"
                )
            }
            Self::Client(error) => write!(formatter, "could not start Copilot: {error}"),
            Self::Session(error) => write!(formatter, "could not create Copilot session: {error}"),
            Self::SessionCatalog(error) => {
                write!(formatter, "could not list session models: {error}")
            }
            Self::InvalidSessionCatalog(error) => {
                write!(formatter, "could not decode session model catalog: {error}")
            }
            Self::StaleRememberedModel(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CurrentDirectory(error) => Some(error),
            Self::Client(error) | Self::Session(error) | Self::SessionCatalog(error) => Some(error),
            Self::InvalidSessionCatalog(error) => Some(error),
            Self::StaleRememberedModel(error) => Some(error),
        }
    }
}

#[derive(Debug)]
pub enum CatalogError {
    InvalidEntry {
        index: usize,
        source: serde_json::Error,
    },
    MissingModelId {
        index: usize,
    },
    MissingRegisteredModel {
        model: String,
    },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEntry { index, .. } => {
                write!(formatter, "session model catalog entry {index} is invalid")
            }
            Self::MissingModelId { index } => {
                write!(
                    formatter,
                    "session model catalog entry {index} has no model id"
                )
            }
            Self::MissingRegisteredModel { model } => write!(
                formatter,
                "session model catalog did not include registered model '{model}'"
            ),
        }
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidEntry { source, .. } => Some(source),
            Self::MissingModelId { .. } | Self::MissingRegisteredModel { .. } => None,
        }
    }
}

fn models_from_session_catalog(entries: Vec<Value>) -> Result<Vec<Model>, CatalogError> {
    entries
        .into_iter()
        .enumerate()
        .map(|(index, mut entry)| decode_session_model(index, &mut entry))
        .collect()
}

fn merge_hosted_model_metadata(
    mut session_models: Vec<Model>,
    hosted_models: &[Model],
) -> Vec<Model> {
    for hosted_model in hosted_models {
        if let Some(session_model) = session_models
            .iter_mut()
            .find(|session_model| session_model.id == hosted_model.id)
        {
            *session_model = hosted_model.clone();
        } else {
            session_models.push(hosted_model.clone());
        }
    }
    session_models
}

fn apply_documented_openai_model_metadata(
    models: &mut [Model],
    registry: &ProviderRegistry,
    config: &ProviderConfigFile,
) {
    for registered in registry.models() {
        let Some(profile) = config.providers.get(&registered.provider) else {
            continue;
        };
        if profile.wire_api != "responses"
            || !matches!(
                crate::provider::normalize_base_url(&profile.base_url),
                Ok(url) if url == "https://api.openai.com/v1"
            )
            || !matches!(registered.id.as_str(), "gpt-6-luna" | "gpt-6.1-terra")
        {
            continue;
        }
        let qualified_id = format!("{}/{}", registered.provider, registered.id);
        if let Some(model) = models.iter_mut().find(|model| model.id == qualified_id) {
            if model.supported_reasoning_efforts.is_none() {
                model.supported_reasoning_efforts = Some(
                    ["low", "medium", "high", "xhigh", "max", "none"]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                );
                if model.default_reasoning_effort.is_none() {
                    model.default_reasoning_effort = Some("medium".to_string());
                }
            }
        }
    }
}

fn decode_session_model(index: usize, entry: &mut Value) -> Result<Model, CatalogError> {
    let Some(object) = entry.as_object_mut() else {
        let source = serde_json::from_value::<Model>(entry.clone()).unwrap_err();
        return Err(CatalogError::InvalidEntry { index, source });
    };
    let model_id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|model_id| !model_id.trim().is_empty())
        .ok_or(CatalogError::MissingModelId { index })?
        .to_string();
    if matches!(object.get("name"), None | Some(Value::Null)) {
        object.insert("name".to_string(), Value::String(model_id.clone()));
    }
    if matches!(object.get("capabilities"), None | Some(Value::Null)) {
        object.insert(
            "capabilities".to_string(),
            Value::Object(serde_json::Map::new()),
        );
    }
    serde_json::from_value(entry.clone())
        .map_err(|source| CatalogError::InvalidEntry { index, source })
}

/// `provider_config_path` is where `provider_config` was loaded from (spec §5.5) — `AppRuntime`
/// holds onto both for later writes from `switch_model`, reusing this already-loaded struct
/// rather than reloading from disk.
pub async fn connect(
    config: &AppConfig,
    provider_config: &ProviderConfigFile,
    provider_config_path: &Path,
) -> Result<AppRuntime, StartupError> {
    connect_inner(config, provider_config, provider_config_path, None).await
}

pub async fn connect_with_toolset(
    config: &AppConfig,
    provider_config: &ProviderConfigFile,
    provider_config_path: &Path,
    requested_toolset: Toolset,
) -> Result<AppRuntime, StartupError> {
    connect_inner(
        config,
        provider_config,
        provider_config_path,
        Some(requested_toolset),
    )
    .await
}

/// Builds the [`ProviderSettings`] `provider.rs::discover` needs from a config-file profile.
/// Profiles are already validated at config-load time (`provider_config::validate`), so a
/// construction failure here is treated the same as a discovery failure (spec §4.2): skip with a
/// banner rather than aborting startup.
fn provider_settings_for(
    name: &str,
    profile: &ProviderProfile,
) -> Result<ProviderSettings, String> {
    ProviderSettings::new(
        name,
        profile.base_url.clone(),
        profile.wire_api.clone(),
        profile.api_key.clone(),
    )
    .map(|settings| settings.with_context_window(profile.context_window))
    .map_err(|error| error.to_string())
}

/// Runs `provider.rs::discover` once per configured non-`copilot` provider profile, concurrently
/// (spec §4.1), bounded by `discover`'s own per-request timeout so N unreachable providers cost
/// one timeout period rather than N serialized ones. Successes are merged via
/// `ProviderRegistry`'s `FromIterator` impl; failures never abort startup and instead become one
/// `EventUpdate::Banner` each (spec §4.2). Returns `None` when there were no configured providers
/// or every one of them failed.
async fn discover_provider_registry(
    providers: &std::collections::BTreeMap<String, ProviderProfile>,
) -> (Option<ProviderRegistry>, Vec<EventUpdate>) {
    let attempts = providers.iter().map(|(name, profile)| {
        let settings = provider_settings_for(name, profile);
        let name = name.clone();
        async move {
            match settings {
                Ok(settings) => crate::provider::discover(&settings)
                    .await
                    .map_err(|error| (name, error.to_string())),
                Err(error) => Err((name, error)),
            }
        }
    });
    let results = futures_util::future::join_all(attempts).await;

    let mut registries = Vec::new();
    let mut banners = Vec::new();
    for result in results {
        match result {
            Ok(registry) => {
                banners.extend(
                    registry
                        .warnings()
                        .iter()
                        .map(|warning| EventUpdate::Banner {
                            severity: BannerSeverity::Warning,
                            message: warning.clone(),
                            url: None,
                        }),
                );
                registries.push(registry);
            }
            Err((name, error)) => banners.push(EventUpdate::Banner {
                severity: BannerSeverity::Warning,
                message: format!("provider '{name}' is unreachable and was skipped: {error}"),
                url: None,
            }),
        }
    }

    let registry: ProviderRegistry = registries.into_iter().collect();
    let registry = (!registry.providers().is_empty()).then_some(registry);
    (registry, banners)
}

/// Empty [`ListModelsHandler`] used when `default_provider` resolves to anything other than
/// `"copilot"` (spec §2.2): it satisfies `ClientOptions::on_list_models` so `Client::list_models`
/// never issues the real `models.list` RPC, and the session's models come entirely from the
/// configured provider registry instead.
struct EmptyModelCatalog;

#[async_trait::async_trait]
impl copilot_sdk::ListModelsHandler for EmptyModelCatalog {
    async fn list_models(&self) -> copilot_sdk::Result<Vec<Model>> {
        Ok(Vec::new())
    }
}

/// Builds the [`ClientOptions`] for the configured provider set. A named provider may be the
/// active default while Copilot remains configured, so the hosted catalog must stay available in
/// that case; only a genuinely local-only configuration disables the Copilot fallback/catalog.
fn client_options_for(
    config: &AppConfig,
    working_directory: &Path,
    provider_config: &ProviderConfigFile,
) -> ClientOptions {
    let options = config.client_options_in(working_directory);
    if provider_config.copilot.is_some()
        || ProviderIdentity::parse(&provider_config.default_provider).is_copilot()
    {
        options
    } else {
        options
            .with_github(|github| github.with_use_logged_in_user(false))
            .with_models(|models| models.with_list_models_handler(EmptyModelCatalog))
    }
}

async fn connect_inner(
    config: &AppConfig,
    provider_config: &ProviderConfigFile,
    provider_config_path: &Path,
    requested_toolset: Option<Toolset>,
) -> Result<AppRuntime, StartupError> {
    let working_directory = config
        .working_directory()
        .map_err(StartupError::CurrentDirectory)?;
    let mut skill_catalog = SkillCatalog::discover(&working_directory);
    let (permission_handler, permission_requests) = permission_handler(
        working_directory.clone(),
        config.approves_everything(),
        config.accepts_edits(),
        config.permission_rules(&working_directory),
    );
    let client_options = client_options_for(config, &working_directory, provider_config);
    let client = Client::start(client_options)
        .await
        .map_err(StartupError::Client)?;
    let hosted_models = client.list_models().await.map_err(StartupError::Client)?;
    skill_catalog
        .hide_unlisted(runtime_skill_names(&client, &working_directory, &skill_catalog).await);
    let active_skill_selection = SkillSelection::initial(&skill_catalog, config.skills);
    let (provider_registry, mut startup_banners) =
        discover_provider_registry(&provider_config.providers).await;
    if crate::config::uses_bundled_runtime() {
        startup_banners.push(EventUpdate::Banner {
            severity: BannerSeverity::Warning,
            message: "Copilot CLI not found on PATH; using the bundled runtime, which cannot run \
                      custom agents as subagents. Install the Copilot CLI or set COPILOT_CLI_PATH."
                .to_string(),
            url: None,
        });
    }
    let active_toolset = requested_toolset.unwrap_or_else(Toolset::lean);

    let active_model_options = match remembered_model_options(provider_config) {
        Some(options) => {
            validate_remembered_model(&options, &hosted_models, provider_registry.as_ref())
                .map_err(StartupError::StaleRememberedModel)?;
            options
        }
        None => ActiveModelOptions::default(),
    };
    let active_model_options = match &config.model {
        Some(model) => ActiveModelOptions {
            model: Some(model.clone()),
            ..ActiveModelOptions::default()
        },
        None => active_model_options,
    };

    let session_config = config
        .session_config_in_with_registry_and_toolset(
            &working_directory,
            provider_registry.as_ref(),
            active_toolset,
        )
        .with_permissions(|permissions| permissions.with_on_request(permission_handler.clone()));
    let claude_hooks = crate::claude_hooks::for_project(&working_directory);
    let (runtime_compaction_threshold, compact_at) =
        crate::claude_hooks::compaction_plan(crate::claude_hooks::autocompact_override());
    for directory in &config.add_dir {
        crate::permissions::add_root(working_directory.join(directory));
    }
    let extras = ClaudeExtras {
        working_directory: working_directory.clone(),
        mcp_config: config.mcp_config.clone(),
        hooks: claude_hooks.clone(),
        runtime_compaction_threshold,
        enabled_mcp_servers: Default::default(),
    };
    let mut session_config = with_claude_extras!(session_config, &extras);
    active_skill_selection.apply_session_config(&skill_catalog, &mut session_config);
    session_config.model = active_model_options.model.clone();
    session_config.inference.reasoning_effort = active_model_options.reasoning_effort.clone();
    session_config.inference.context_tier = active_model_options.context_tier.clone();
    let session = client
        .create_session(session_config)
        .await
        .map_err(StartupError::Session)?;
    let models = match provider_registry.as_ref() {
        Some(registry) => {
            let catalog = session
                .rpc()
                .model()
                .list()
                .await
                .map_err(StartupError::SessionCatalog)?;
            let models = models_from_session_catalog(catalog.list)
                .map_err(StartupError::InvalidSessionCatalog)?;
            let mut models = merge_hosted_model_metadata(models, &hosted_models);
            for model_id in registry.qualified_model_ids() {
                if !models.iter().any(|model| model.id == model_id) {
                    return Err(StartupError::InvalidSessionCatalog(
                        CatalogError::MissingRegisteredModel { model: model_id },
                    ));
                }
            }
            apply_documented_openai_model_metadata(&mut models, registry, provider_config);
            models
        }
        None => hosted_models,
    };
    let session_start_time = client
        .get_session_metadata(session.id())
        .await
        .map_err(StartupError::Client)?
        .map(|metadata| metadata.start_time);

    Ok(AppRuntime {
        client,
        permission_requests,
        permission_handler,
        session,
        models,
        provider_registry,
        startup_banners,
        working_directory,
        startup_config: config.clone(),
        provider_config: provider_config.clone(),
        provider_config_path: provider_config_path.to_path_buf(),
        session_start_time,
        active_model_options,
        active_toolset,
        toolset_provenance: ToolsetProvenance::Default,
        skill_catalog,
        active_skill_selection,
        conversation_has_history: false,
        claude_hooks,
        compact_at,
        enabled_mcp_servers: Default::default(),
        runtime_compaction_threshold,
    })
}

/// Every skill the runtime would offer in `working_directory`, including Copilot's built-in
/// ones, or none if it cannot tell.
async fn runtime_skill_names(
    client: &Client,
    working_directory: &Path,
    catalog: &SkillCatalog,
) -> Vec<String> {
    let request = copilot_sdk::rpc::SkillsDiscoverRequest {
        project_paths: Some(vec![working_directory.to_string_lossy().into_owned()]),
        skill_directories: Some(
            catalog
                .skill_directories()
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        ),
        ..Default::default()
    };
    match client.rpc().skills().discover(request).await {
        Ok(list) => list.skills.into_iter().map(|skill| skill.name).collect(),
        Err(_) => Vec::new(),
    }
}

/// Claude-compatible session additions shared by create, resume, and replace: hooks, the
/// compaction threshold, MCP servers, and `--add-dir`/`/add-dir` directories.
struct ClaudeExtras {
    working_directory: PathBuf,
    mcp_config: Vec<PathBuf>,
    hooks: Option<Arc<crate::claude_hooks::ClaudeHooks>>,
    runtime_compaction_threshold: Option<f64>,
    enabled_mcp_servers: std::collections::BTreeSet<String>,
}

impl ClaudeExtras {
    /// Every configured MCP server: Claude config files and `--mcp-config`.
    fn all_mcp_servers(
        &self,
    ) -> copilot_sdk::IndexMap<String, copilot_sdk::types::McpServerConfig> {
        crate::settings::mcp_servers(
            &self.working_directory,
            crate::settings::home_dir().as_deref(),
            &self.mcp_config,
        )
    }

    /// The servers the session starts: `--mcp-config` ones, and those enabled with `/mcp`.
    /// Tool schemas cost context, so servers found in Claude config files start off.
    fn mcp_servers(&self) -> copilot_sdk::IndexMap<String, copilot_sdk::types::McpServerConfig> {
        let explicit = crate::settings::mcp_config_servers(&self.mcp_config);
        let mut servers = self.all_mcp_servers();
        servers.retain(|name, _| {
            explicit.contains_key(name) || self.enabled_mcp_servers.contains(name)
        });
        servers
    }
}

/// Applies [`ClaudeExtras`] to a `CreateSessionOptions` or `ResumeSessionOptions` (same builders).
macro_rules! with_claude_extras {
    ($config:expr, $extras:expr) => {{
        let extras: &ClaudeExtras = $extras;
        let mut config = $config;
        if let Some(threshold) = extras.runtime_compaction_threshold {
            config.state.infinite_sessions = Some(
                copilot_sdk::types::InfiniteSessionConfig::new()
                    .with_background_compaction_threshold(threshold),
            );
        }
        // Claude hooks run through picopilot so Claude's output rules apply; the runtime's
        // own file-hook discovery would otherwise run them a second time.
        if let Some(hooks) = extras.hooks.clone() {
            config = config.with_hooks(|options| {
                options
                    .with_handlers(hooks)
                    .with_enable_repository_hooks(false)
                    .with_directories(crate::claude_hooks::native_hook_directories(
                        &extras.working_directory,
                    ))
            });
        }
        let directories = crate::permissions::extra_roots();
        if !directories.is_empty() {
            config.filesystem.additional_directories = Some(directories);
        }
        let mcp_servers = extras.mcp_servers();
        if !mcp_servers.is_empty() {
            config
                .tools
                .available_tools
                .get_or_insert_with(Vec::new)
                .extend(crate::settings::mcp_tool_patterns(&mcp_servers));
            config = config.with_mcp(|mcp| mcp.with_servers(mcp_servers));
        }
        config
    }};
}
use with_claude_extras;

/// Builds the message for a prompt, attaching each `@path` mention (Claude's file references)
/// that names an existing file or directory under `working_directory`.
pub fn prompt_message(prompt: String, working_directory: &Path) -> MessageOptions {
    use copilot_sdk::types::Attachment;
    let attachments: Vec<Attachment> = prompt
        .split_whitespace()
        .filter_map(|word| word.strip_prefix('@'))
        .map(|mention| mention.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']))
        .filter(|mention| !mention.is_empty())
        .filter_map(|mention| {
            let path = working_directory.join(mention);
            let display_name = Some(mention.to_string());
            if path.is_file() {
                // Like Claude, inline text content (first 2000 lines) so no tool call is needed.
                Some(match std::fs::read_to_string(&path) {
                    Ok(content) => inline_file(path, display_name, &content),
                    Err(_) => Attachment::File {
                        path,
                        display_name,
                        line_range: None,
                    },
                })
            } else if path.is_dir() {
                Some(Attachment::Directory { path, display_name })
            } else {
                None
            }
        })
        .collect();
    let message = MessageOptions::new(prompt);
    if attachments.is_empty() {
        message
    } else {
        message.with_attachments(attachments)
    }
}

const MENTION_LINE_LIMIT: usize = 2000;

fn inline_file(
    path: PathBuf,
    display_name: Option<String>,
    content: &str,
) -> copilot_sdk::types::Attachment {
    use copilot_sdk::types::{Attachment, AttachmentSelectionPosition, AttachmentSelectionRange};
    let lines: Vec<&str> = content.lines().take(MENTION_LINE_LIMIT).collect();
    let end = AttachmentSelectionPosition {
        line: lines.len().saturating_sub(1) as u32,
        character: lines.last().map_or(0, |line| line.chars().count()) as u32,
    };
    Attachment::Selection {
        file_path: path,
        text: lines.join("\n"),
        display_name,
        selection: AttachmentSelectionRange {
            start: AttachmentSelectionPosition {
                line: 0,
                character: 0,
            },
            end,
        },
    }
}

#[cfg(test)]
mod mention_tests {
    #[test]
    fn attaches_existing_mentions_only() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let message = super::prompt_message(
            "see @Cargo.toml, @src and @missing.rs or a@b".to_string(),
            root,
        );
        let attachments = message.attachments.expect("mentions should attach");
        assert_eq!(attachments.len(), 2);
        assert!(matches!(
            &attachments[0],
            copilot_sdk::types::Attachment::Selection { text, .. } if text.contains("[package]")
        ));
    }
}
