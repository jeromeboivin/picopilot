use std::path::{Path, PathBuf};

use clap::Parser;
use copilot_sdk::types::{CreateSessionOptions, Model, SystemMessageConfig};
use copilot_sdk::{ClientMode, ClientOptions, RuntimeConnection, SpawnedProcessOptions};

use crate::provider::ProviderRegistry;
use crate::toolset::{Toolset, CANONICAL_TOOLS, EXCLUDED_TOOLS};

pub const V1_AVAILABLE_TOOLS: &[&str] = CANONICAL_TOOLS;
pub const V1_EXCLUDED_TOOLS: &[&str] = EXCLUDED_TOOLS;

/// The SDK's bundled `copilot-runtime` is a standalone server that cannot
/// resolve custom agent prompts, so `task` calls to custom agents fail on it.
/// Prefer an installed Copilot CLI, which hosts those session effects.
/// Returns `None` when `COPILOT_CLI_PATH` already selects a CLI (the SDK
/// honors it) or when no `copilot` is found on `PATH`.
pub(crate) fn installed_copilot_cli() -> Option<PathBuf> {
    if std::env::var_os("COPILOT_CLI_PATH").is_some_and(|path| Path::new(&path).is_file()) {
        return None;
    }
    find_copilot_on_path(std::env::var_os("PATH")?.as_os_str())
}

/// The Copilot CLI to hand `/login` to: `COPILOT_CLI_PATH`, else `copilot` on `PATH`.
pub(crate) fn copilot_program() -> String {
    std::env::var("COPILOT_CLI_PATH")
        .ok()
        .filter(|path| Path::new(path).is_file())
        .or_else(|| installed_copilot_cli().map(|path| path.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "copilot".to_string())
}

pub(crate) fn uses_bundled_runtime() -> bool {
    installed_copilot_cli().is_none()
        && !std::env::var_os("COPILOT_CLI_PATH").is_some_and(|path| Path::new(&path).is_file())
}

fn find_copilot_on_path(path: &std::ffi::OsStr) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["copilot.exe", "copilot.cmd"]
    } else {
        &["copilot"]
    };
    names.iter().find_map(|name| {
        std::env::split_paths(path)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

impl AppConfig {
    /// The system prompt: empty unless `--minimal-prompt`, `--agents-md` or
    /// `--append-system-prompt` add to it.
    pub fn system_prompt(&self, working_directory: &Path) -> String {
        let mut parts = Vec::new();
        if self.minimal_prompt {
            parts.push(minimal_prompt(working_directory));
        }
        if self.agents_md {
            parts.extend(
                agents_md_files(working_directory)
                    .into_iter()
                    .filter_map(|path| {
                        let text = std::fs::read_to_string(&path).ok()?;
                        Some(format!("# {}\n\n{}", path.display(), text.trim()))
                    }),
            );
        }
        parts.extend(self.append_system_prompt.clone());
        parts.join("\n\n")
    }
}

fn minimal_prompt(working_directory: &Path) -> String {
    format!(
        "You are a coding agent. Working directory: {}. OS: {}. Date: {}.\n\
         View a file before editing it. Use edit to change existing files and create only for \
         new files or full rewrites. Search with the shell (rg, grep, find, git). Keep replies \
         short and name the files you changed.",
        working_directory.display(),
        std::env::consts::OS,
        today()
    )
}

/// Today's UTC date as `YYYY-MM-DD`.
fn today() -> String {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() / 86_400) as i64;
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// AGENTS.md (or CLAUDE.md where a directory has none) in `working_directory` and each parent,
/// outermost first.
fn agents_md_files(working_directory: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = working_directory
        .ancestors()
        .filter_map(|directory| {
            ["AGENTS.md", "CLAUDE.md"]
                .iter()
                .map(|name| directory.join(name))
                .find(|path| path.is_file())
        })
        .collect();
    files.reverse();
    files
}

pub(crate) fn system_message_config_with(append: Option<&str>) -> SystemMessageConfig {
    SystemMessageConfig::new()
        .with_mode("replace")
        .with_content(append.unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
    #[value(name = "stream-json")]
    StreamJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PermissionMode {
    /// Ask before project edits (showing the diff), shell, task, and out-of-project writes
    Default,
    /// Like default, but project edits are accepted without asking
    #[value(name = "acceptEdits")]
    AcceptEdits,
    /// Plan without making changes
    Plan,
    /// Approve everything without asking
    #[value(name = "bypassPermissions")]
    BypassPermissions,
}

#[derive(Debug, Clone, Parser, PartialEq, Eq)]
#[command(
    name = "picopilot",
    version,
    about = "A minimalist Copilot coding agent. Starts an interactive session by default; use -p for non-interactive output.",
    after_help = "In a session: /help lists commands; /context shows usage; /context all adds source details. Esc interrupts; Ctrl+C exits."
)]
pub struct AppConfig {
    /// Your prompt
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Project directory (defaults to the current directory)
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,

    /// Print the response and exit (prompt from argument and/or stdin)
    #[arg(short, long)]
    pub print: bool,

    /// Output format with --print
    #[arg(long, value_enum, default_value = "text")]
    pub output_format: OutputFormat,

    /// Continue the most recent conversation in this directory
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,

    /// Resume a conversation by session ID
    #[arg(
        short,
        long,
        value_name = "SESSION_ID",
        conflicts_with = "continue_session"
    )]
    pub resume: Option<String>,

    /// Model for this session (overrides the remembered default)
    #[arg(long)]
    pub model: Option<String>,

    /// Append text to the (empty) system prompt
    #[arg(long, value_name = "PROMPT")]
    pub append_system_prompt: Option<String>,

    /// Add a short system prompt: working directory, OS, date, tool guidance (~100 tokens)
    #[arg(long)]
    pub minimal_prompt: bool,

    /// Add the project's AGENTS.md files (or CLAUDE.md) to the system prompt
    #[arg(long)]
    pub agents_md: bool,

    /// Enable every discovered skill from the start, with the skill tool that loads them
    #[arg(long)]
    pub skills: bool,

    /// Built-in tools: "default", "" for none, or names like "Bash,Read,Edit"
    #[arg(long, value_name = "TOOLS")]
    pub tools: Option<String>,

    /// Tools to allow without asking, e.g. "Bash(git log:*)" "Edit"
    #[arg(long = "allowedTools", alias = "allowed-tools", value_name = "RULES", num_args = 1..)]
    pub allowed_tools: Vec<String>,

    /// Tools to deny, e.g. "Bash(rm:*)"
    #[arg(long = "disallowedTools", alias = "disallowed-tools", value_name = "RULES", num_args = 1..)]
    pub disallowed_tools: Vec<String>,

    /// Additional directories the agent may access and edit
    #[arg(long, value_name = "DIR", num_args = 1..)]
    pub add_dir: Vec<PathBuf>,

    /// Load MCP servers from JSON files (Claude `{"mcpServers": {...}}` format)
    #[arg(long, value_name = "FILE", num_args = 1..)]
    pub mcp_config: Vec<PathBuf>,

    /// Permission mode for the session
    #[arg(long, value_enum, default_value = "default")]
    pub permission_mode: PermissionMode,

    /// Approve every tool permission request without asking
    #[arg(long)]
    pub dangerously_skip_permissions: bool,

    #[arg(long, env = "PICOPILOT_REDUCED_MOTION")]
    pub reduced_motion: bool,

    /// Open the setup wizard on top of whatever provider configuration already exists, then
    /// exit without starting a session (spec §2.1/§2.4).
    #[arg(long)]
    pub configure: bool,
}

impl AppConfig {
    /// Claude's `acceptEdits` mode: project file edits need no confirmation.
    pub fn accepts_edits(&self) -> bool {
        self.permission_mode == PermissionMode::AcceptEdits
    }

    pub fn approves_everything(&self) -> bool {
        self.dangerously_skip_permissions
            || self.permission_mode == PermissionMode::BypassPermissions
    }

    /// Settings-file rules (`~/.claude`, project `.claude`) plus `--allowedTools`/`--disallowedTools`.
    pub fn permission_rules(&self, project: &Path) -> crate::rules::PermissionRules {
        use crate::rules::{split_rule_list, PermissionRules, RuleDecision};
        let home = crate::settings::home_dir();
        let mut rules = PermissionRules::load_settings(project, home.as_deref());
        rules.add(RuleDecision::Allow, split_rule_list(&self.allowed_tools));
        rules.add(RuleDecision::Deny, split_rule_list(&self.disallowed_tools));
        rules
    }

    pub fn starts_in_plan_mode(&self) -> bool {
        self.permission_mode == PermissionMode::Plan
    }

    pub fn working_directory(&self) -> Result<PathBuf, std::io::Error> {
        let current_directory = std::env::current_dir()?;
        Ok(match self.project.as_deref() {
            Some(project) if project.is_absolute() => project.to_path_buf(),
            Some(project) => current_directory.join(project),
            None => current_directory,
        })
    }

    pub fn client_options_in(&self, working_directory: &Path) -> ClientOptions {
        let process = SpawnedProcessOptions::new().with_working_directory(working_directory);
        let process = match installed_copilot_cli() {
            Some(program) => process.with_program(program),
            None => process,
        };
        ClientOptions::new(ClientMode::CodingAgent)
            .with_runtime(RuntimeConnection::for_spawned_stdio(process))
    }

    pub fn session_config(&self) -> CreateSessionOptions {
        self.session_config_with_registry(None)
    }

    pub fn session_config_with_registry(
        &self,
        registry: Option<&ProviderRegistry>,
    ) -> CreateSessionOptions {
        self.session_config_with_registry_and_toolset(registry, Toolset::all())
    }

    pub fn session_config_with_registry_and_toolset(
        &self,
        registry: Option<&ProviderRegistry>,
        toolset: Toolset,
    ) -> CreateSessionOptions {
        let mut session = CreateSessionOptions::default()
            .with_client_name("picopilot")
            .with_events(|events| events.with_streaming(true))
            .with_tools(|tools| {
                tools
                    .with_available_tools(toolset.available_tools())
                    .with_excluded_tools(EXCLUDED_TOOLS.iter().copied())
            })
            .with_system_message(system_message_config_with(
                self.append_system_prompt.as_deref(),
            ));
        crate::agents::configure_session(&mut session);
        if let Some(registry) = registry {
            session = session.with_inference(|inference| {
                inference
                    .with_providers(registry.providers().to_vec())
                    .with_models(registry.models().to_vec())
            });
        }
        session
    }

    pub fn session_config_in(&self, working_directory: impl Into<PathBuf>) -> CreateSessionOptions {
        self.session_config_in_with_registry(working_directory, None)
    }

    pub fn session_config_in_with_registry(
        &self,
        working_directory: impl Into<PathBuf>,
        registry: Option<&ProviderRegistry>,
    ) -> CreateSessionOptions {
        self.session_config_in_with_registry_and_toolset(
            working_directory,
            registry,
            Toolset::all(),
        )
    }

    pub fn session_config_in_with_registry_and_toolset(
        &self,
        working_directory: impl Into<PathBuf>,
        registry: Option<&ProviderRegistry>,
        toolset: Toolset,
    ) -> CreateSessionOptions {
        let working_directory = working_directory.into();
        let mut session = self
            .session_config_with_registry_and_toolset(registry, toolset)
            .with_tools(|tools| {
                tools.with_definitions(crate::lean_tools::definitions(&working_directory, toolset))
            })
            .with_system_message(system_message_config_with(Some(
                &self.system_prompt(&working_directory),
            )));
        session.working_directory = Some(working_directory);
        session
    }
}

pub(crate) fn supported_context_tiers(model: &Model) -> Vec<String> {
    let mut supported = model.supported_context_tiers.clone().unwrap_or_default();
    if let Some(token_prices) = model
        .billing
        .as_ref()
        .and_then(|billing| billing.token_prices.as_ref())
    {
        if !supported.iter().any(|tier| tier == "default") {
            supported.push("default".to_string());
        }
        if token_prices.long_context.is_some()
            && !supported.iter().any(|tier| tier == "long_context")
        {
            supported.push("long_context".to_string());
        }
    }
    supported
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use crate::provider::ProviderRegistry;
    use crate::toolset::Toolset;

    use super::{system_message_config_with, AppConfig};

    #[test]
    fn parses_the_configure_flag() {
        let config = AppConfig::try_parse_from(["picopilot", "--configure"])
            .expect("--configure should parse");

        assert!(config.configure);
    }

    #[test]
    fn configure_defaults_to_false() {
        let config =
            AppConfig::try_parse_from(["picopilot"]).expect("default options should parse");

        assert!(!config.configure);
    }

    #[test]
    fn parses_claude_style_flags() {
        let config = AppConfig::try_parse_from([
            "picopilot",
            "-p",
            "hello",
            "--output-format",
            "json",
            "-c",
            "--model",
            "gpt-5",
            "--dangerously-skip-permissions",
        ])
        .expect("claude-style flags should parse");

        assert!(config.print && config.continue_session && config.dangerously_skip_permissions);
        assert_eq!(config.prompt.as_deref(), Some("hello"));
        assert_eq!(config.output_format, super::OutputFormat::Json);
        assert_eq!(config.model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn rejects_the_removed_reasoning_effort_flag() {
        let error = AppConfig::try_parse_from(["picopilot", "--reasoning-effort", "high"])
            .expect_err("--reasoning-effort was removed in favor of the config file");

        assert!(error.to_string().contains("unexpected argument"));
    }

    #[test]
    fn rejects_the_removed_context_tier_flag() {
        let error = AppConfig::try_parse_from(["picopilot", "--context-tier", "long_context"])
            .expect_err("--context-tier was removed in favor of the config file");

        assert!(error.to_string().contains("unexpected argument"));
    }

    #[test]
    fn rejects_the_removed_provider_flags() {
        for flag in ["--provider-url", "--provider-name", "--provider-wire-api"] {
            let error = AppConfig::try_parse_from(["picopilot", flag, "value"])
                .expect_err("provider CLI flags were removed in favor of the config file");

            assert!(error.to_string().contains("unexpected argument"));
        }
    }

    #[test]
    fn parses_and_resolves_the_named_project_path() {
        let config = AppConfig::try_parse_from(["picopilot", "--project", "projects/demo"])
            .expect("the named project path should parse");
        let expected = std::env::current_dir()
            .expect("the test should have a current directory")
            .join("projects/demo");

        assert_eq!(config.working_directory().unwrap(), expected);
    }

    #[test]
    fn finds_an_installed_copilot_cli_on_path() {
        let directory =
            std::env::temp_dir().join(format!("picopilot-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let name = if cfg!(windows) {
            "copilot.exe"
        } else {
            "copilot"
        };
        let empty = std::env::join_paths([directory.join("missing")]).unwrap();
        assert_eq!(super::find_copilot_on_path(&empty), None);
        std::fs::write(directory.join(name), "").unwrap();
        let path = std::env::join_paths([directory.join("missing"), directory.clone()]).unwrap();
        assert_eq!(
            super::find_copilot_on_path(&path),
            Some(directory.join(name))
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn system_prompt_is_empty_unless_options_add_to_it() {
        let root = std::env::temp_dir().join(format!("pp-prompt-{}", std::process::id()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(root.join("AGENTS.md"), "outer rules\n").unwrap();
        std::fs::write(project.join("CLAUDE.md"), "inner rules\n").unwrap();

        let config = AppConfig::try_parse_from(["picopilot"]).unwrap();
        assert_eq!(config.system_prompt(&project), "");

        let config =
            AppConfig::try_parse_from(["picopilot", "--agents-md", "--append-system-prompt", "x"])
                .unwrap();
        let prompt = config.system_prompt(&project);
        let outer = prompt.find("outer rules").unwrap();
        let inner = prompt.find("inner rules").unwrap();
        assert!(outer < inner && prompt.ends_with("\n\nx"));

        let config = AppConfig::try_parse_from(["picopilot", "--minimal-prompt"]).unwrap();
        let prompt = config.system_prompt(&project);
        assert!(prompt.contains(&project.display().to_string()) && !prompt.contains("rules"));
        let date = super::today();
        assert!(date.len() == 10 && date.starts_with("20"), "{date}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn builds_a_streaming_session_with_the_v1_tool_policy() {
        let config =
            AppConfig::try_parse_from(["picopilot"]).expect("default options should parse");

        let session = config.session_config();

        assert_eq!(session.events.streaming, Some(true));
        assert_eq!(session.enable_config_discovery, Some(true));
        let shell_tool = if cfg!(windows) { "powershell" } else { "bash" };
        assert_eq!(
            session.tools.available_tools,
            Some(
                [
                    shell_tool,
                    "view",
                    "edit",
                    "create",
                    "apply_patch",
                    "grep",
                    "glob",
                    "task",
                    "list_agents",
                    "read_agent",
                    "write_agent",
                    "ask_user",
                    "skill"
                ]
                .into_iter()
                .map(String::from)
                .collect()
            )
        );
        assert_eq!(
            session.tools.excluded_tools,
            Some(
                ["web_fetch", "web_search"]
                    .into_iter()
                    .map(String::from)
                    .collect()
            )
        );
        assert_eq!(
            session
                .system_message
                .as_ref()
                .and_then(|config| config.mode.as_deref()),
            Some("replace")
        );
        assert_eq!(
            session
                .system_message
                .as_ref()
                .and_then(|config| config.content.as_deref()),
            Some("")
        );
        assert!(session
            .system_message
            .as_ref()
            .and_then(|config| config.sections.as_ref())
            .is_none());
        assert!(session.system_message_transform.is_none());
    }

    #[test]
    fn serializes_shell_only_and_empty_toolsets_as_explicit_allowlists() {
        let config =
            AppConfig::try_parse_from(["picopilot"]).expect("default options should parse");

        let shell_only =
            config.session_config_with_registry_and_toolset(None, Toolset::shell_only());
        assert_eq!(
            shell_only.tools.available_tools,
            Some(vec![if cfg!(windows) {
                "powershell".to_string()
            } else {
                "bash".to_string()
            }])
        );

        let empty = config.session_config_with_registry_and_toolset(None, Toolset::empty());
        assert_eq!(empty.tools.available_tools, Some(Vec::new()));
    }

    #[test]
    fn replaces_the_system_message_with_empty_content() {
        let config = system_message_config_with(None);
        assert_eq!(config.mode.as_deref(), Some("replace"));
        assert_eq!(config.content.as_deref(), Some(""));
        assert!(config.sections.is_none());
    }

    #[test]
    fn propagates_the_working_directory_to_client_and_session() {
        let config =
            AppConfig::try_parse_from(["picopilot"]).expect("default options should parse");
        let working_directory = Path::new("C:\\dev\\picopilot");

        let client_options = config.client_options_in(working_directory);
        let session_config = config.session_config_in(working_directory);

        let Some(copilot_sdk::RuntimeConnection::SpawnedStdio(process)) = &client_options.runtime
        else {
            panic!("picopilot spawns the Copilot CLI over stdio");
        };
        assert_eq!(process.working_directory, working_directory);
        assert_eq!(
            session_config.working_directory.as_deref(),
            Some(working_directory)
        );
    }

    #[test]
    fn applies_a_registry_to_session_creation_without_changing_hosted_defaults() {
        let config =
            AppConfig::try_parse_from(["picopilot"]).expect("default options should parse");
        let settings =
            crate::provider::ProviderSettings::default_for("http://localhost:11434/v1").unwrap();
        let registry = ProviderRegistry::from_model_ids(&settings, ["qwen:7b"]).unwrap();

        let session = config.session_config_with_registry(Some(&registry));

        assert_eq!(session.inference.providers.as_ref().map(Vec::len), Some(1));
        assert_eq!(session.inference.models.as_ref().map(Vec::len), Some(1));
        assert_eq!(session.inference.models.as_ref().unwrap()[0].id, "qwen:7b");
        assert!(session.inference.default_provider.is_none());
    }
}
