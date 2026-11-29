use crate::events::{
    context_attribution_snapshot, todo_snapshot, usage_metrics_snapshot, BannerSeverity,
    ContextAttributionSnapshot, EventUpdate, ShellCompletion, ShellExitMetadata, TodoSnapshot,
    UsageMetricsSnapshot, UsageSnapshot,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::{pending, Future};
use std::hash::{Hash, Hasher};
use std::io;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures_util::StreamExt;
use pulldown_cmark::{Alignment, Event as MarkdownEvent, Options, Parser, Tag, TagEnd};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use ratatui::Terminal;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use copilot_sdk::rpc::{AgentInfo, AgentSelectRequest};
use copilot_sdk::rpc::{FleetStartRequest, FleetStartResult, TasksStartAgentRequest};
use copilot_sdk::subscription::EventSubscription;
use copilot_sdk::subscription::RecvErrorKind;
use copilot_sdk::types::{ContextTier, Model, SessionId, SessionMetadata, SetModelOptions};

use crate::ansi::{plain_from_sanitized, sanitize_ansi, sanitize_plain, AnsiSanitizer};
use crate::input_editor::InputEditor;
use crate::markdown::assistant_markdown_lines;
use crate::palette;
use crate::permissions::{ApprovalDecision, ApprovalRequest};
use crate::runtime::{
    recovery_backoff, AppRuntime, RecoveryError, ResumeError, MAX_RECOVERY_ATTEMPTS,
};
use crate::screen_model::{
    enter_main_screen, render_transcript_payload_with_options, restore_main_screen,
    terminal_options, AgentLaunchPayload, LaunchedAgentPayload, LiveEntryKind, NoticeKind,
    Platform, ScreenChange, ScreenEntry, ScreenModel, SubagentPayload, ToolCallState,
    ToolHeaderPayload, ToolProgressKind, ToolProgressPayload, ToolResultPayload, ToolResultState,
    TranscriptPayload,
};
use crate::skills::{Skill, SkillCatalog, SkillSelection};
use crate::tool_rendering::tool_user_facing_name;
use crate::toolset::{Toolset, CANONICAL_TOOLS, TOOL_COUNT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSelection {
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub context_tier: Option<String>,
}

impl ModelSelection {
    fn sdk_options(&self) -> Result<Option<SetModelOptions>, String> {
        let mut options = SetModelOptions::default();
        let mut has_options = false;

        if let Some(reasoning_effort) = self.reasoning_effort.as_deref() {
            options = options.with_reasoning_effort(reasoning_effort);
            has_options = true;
        }

        if let Some(context_tier) = self.context_tier.as_deref() {
            let context_tier = match context_tier {
                "default" => ContextTier::Default,
                "long_context" => ContextTier::LongContext,
                _ => return Err(format!("unsupported context tier '{context_tier}'")),
            };
            options = options.with_context_tier(context_tier);
            has_options = true;
        }

        Ok(has_options.then_some(options))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    None,
    Quit,
    Send(String),
    StartFleet(String),
    NewConversation,
    Interrupt,
    /// `/compact [instructions]`
    Compact(String),
    ListMcp,
    SetMcpServer(String, bool),
    ShowPermissions,
    Logout,
    AddDir(String),
    CopyLast,
    ShowDiff,
    ShowHooks,
    Export(String),
    /// `!command`: run a shell command directly; the runtime records it in the conversation.
    Shell(String),
    /// Ask the runtime to enter or leave plan mode.
    SetPlanMode(bool),
    /// The runtime already switched plan mode; only update the UI.
    PlanModeChanged(bool),
    Approval(ApprovalDecision),
    LoadSessions,
    LoadModels,
    LoadAgents,
    SelectAgent(Option<String>),
    LoadUsage,
    LoadUsageCommand,
    LoadStatus,
    LocalCommandError(String),
    LoadTodos,
    LoadTools,
    LoadSkills,
    Resume(SessionId),
    SwitchModel(ModelSelection),
    ApplyToolset(Toolset),
    ApplySkills(SkillSelection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    Sessions,
    Models,
    Agents,
    Tools,
    Skills,
    Approval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEntry {
    User(String),
    Diagnostic(String),
    Assistant {
        message_id: String,
        content: String,
        agent_id: Option<String>,
    },
    Reasoning {
        reasoning_id: String,
        content: String,
        agent_id: Option<String>,
    },
    Tool {
        tool_call_id: String,
        tool_name: String,
        arguments: Option<serde_json::Value>,
        success: Option<bool>,
        state: ToolCallState,
        unknown: bool,
        agent_id: Option<String>,
        started_at: u64,
        cwd: PathBuf,
    },
    ToolProgress {
        tool_call_id: String,
        tool_name: String,
        output: String,
        status: String,
        kind: ToolProgressKind,
        agent_id: Option<String>,
        started_at: Option<u64>,
        timeout: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        arguments: Option<serde_json::Value>,
        content: String,
        partial_output: Option<String>,
        shell_completion: Option<ShellCompletion>,
        state: ToolResultState,
        agent_id: Option<String>,
        cwd: PathBuf,
    },
    Subagent {
        name: String,
        tool_call_id: String,
        description: String,
        display_name: String,
        status: SubagentStatus,
        error: Option<String>,
        metrics: Option<SubagentMetrics>,
        agent_id: Option<String>,
    },
    Banner {
        severity: BannerSeverity,
        message: String,
        url: Option<String>,
    },
    Approval {
        category: String,
        tool_name: String,
        details: String,
        status: ApprovalStatus,
    },
    LocalOutput(Vec<Line<'static>>),
    AgentLaunch(Vec<LaunchedAgent>),
    /// End of a turn; carries Claude's `Brewed for 2s` summary when the turn ran a prompt.
    Completed(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedAgent {
    pub tool_call_id: String,
    pub agent: String,
    pub description: String,
    pub prompt: String,
    pub state: ToolCallState,
    pub error: Option<String>,
    pub response: Option<String>,
    pub agent_id: Option<String>,
    pub metrics: Option<SubagentMetrics>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentMetrics {
    pub duration_ms: Option<i64>,
    pub total_tool_calls: Option<i64>,
    pub total_tokens: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalStatus {
    Pending,
    ApprovedOnce,
    Denied,
    Trusted,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusState {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub usage: Option<UsageSnapshot>,
    pub usage_metrics: Option<UsageMetricsSnapshot>,
    pub context_attribution: Option<ContextAttributionSnapshot>,
    pub context_refresh_failed: bool,
    pub usage_metrics_refresh_failed: bool,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletionCandidate {
    command: String,
    description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletionState {
    candidates: Vec<CompletionCandidate>,
    selected_item: usize,
    token_start: usize,
    token_end: usize,
}

const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("/add-dir", "allow access to another directory"),
    ("/agent", "select an agent"),
    ("/clear", "clear conversation history and free up context"),
    (
        "/compact",
        "summarize the conversation; optional focus instructions",
    ),
    ("/context", "show context; all adds source details"),
    ("/copy", "copy the last response to the clipboard"),
    ("/diff", "show uncommitted git changes"),
    ("/effort", "set reasoning effort (model picker)"),
    ("/exit", "exit picopilot"),
    ("/export", "save the conversation as Markdown [file]"),
    ("/fleet", "run work through Fleet"),
    ("/help", "show commands and shortcuts"),
    ("/login", "sign in to GitHub Copilot"),
    ("/logout", "sign out of GitHub Copilot"),
    ("/hooks", "list configured hooks"),
    ("/init", "write a CLAUDE.md describing this codebase"),
    ("/mcp", "list MCP servers; /mcp enable|disable NAME"),
    ("/model", "set the model"),
    ("/permissions", "show permission mode and rules"),
    ("/plan", "toggle plan mode"),
    ("/resume", "open a session to resume"),
    ("/status", "show session and configuration status"),
];

static NEXT_SCREEN_NAMESPACE: AtomicU64 = AtomicU64::new(1);

const SPINNER_FRAME_MS: u64 = 120;
const SPINNER_TICK_MS: u64 = 50;
const SPINNER_STALL_AFTER_MS: u64 = 3_000;
const SPINNER_STALL_RAMP_MS: u64 = 2_000;
const SPINNER_STATUS_AFTER_MS: u64 = 30_000;
const SPINNER_THINKING_MIN_MS: u64 = 2_000;
const SPINNER_THOUGHT_HOLD_MS: u64 = 2_000;
const SPINNER_ERROR_COLOR: (u8, u8, u8) = (171, 43, 63);
const SPINNER_THINKING_INACTIVE: (u8, u8, u8) = (153, 153, 153);
const SPINNER_THINKING_SHIMMER: (u8, u8, u8) = (185, 185, 185);

const BUILTIN_SPINNER_VERBS: &[&str] = &[
    "Accomplishing",
    "Actioning",
    "Actualizing",
    "Architecting",
    "Baking",
    "Beaming",
    "Beboppin'",
    "Befuddling",
    "Billowing",
    "Blanching",
    "Bloviating",
    "Boogieing",
    "Boondoggling",
    "Booping",
    "Bootstrapping",
    "Brewing",
    "Bunning",
    "Burrowing",
    "Calculating",
    "Canoodling",
    "Caramelizing",
    "Cascading",
    "Catapulting",
    "Cerebrating",
    "Channeling",
    "Channelling",
    "Choreographing",
    "Churning",
    "Clauding",
    "Coalescing",
    "Cogitating",
    "Combobulating",
    "Composing",
    "Computing",
    "Concocting",
    "Considering",
    "Contemplating",
    "Cooking",
    "Crafting",
    "Creating",
    "Crunching",
    "Crystallizing",
    "Cultivating",
    "Deciphering",
    "Deliberating",
    "Determining",
    "Dilly-dallying",
    "Discombobulating",
    "Doing",
    "Doodling",
    "Drizzling",
    "Ebbing",
    "Effecting",
    "Elucidating",
    "Embellishing",
    "Enchanting",
    "Envisioning",
    "Evaporating",
    "Fermenting",
    "Fiddle-faddling",
    "Finagling",
    "Flambéing",
    "Flibbertigibbeting",
    "Flowing",
    "Flummoxing",
    "Fluttering",
    "Forging",
    "Forming",
    "Frolicking",
    "Frosting",
    "Gallivanting",
    "Galloping",
    "Garnishing",
    "Generating",
    "Gesticulating",
    "Germinating",
    "Gitifying",
    "Grooving",
    "Gusting",
    "Harmonizing",
    "Hashing",
    "Hatching",
    "Herding",
    "Honking",
    "Hullaballooing",
    "Hyperspacing",
    "Ideating",
    "Imagining",
    "Improvising",
    "Incubating",
    "Inferring",
    "Infusing",
    "Ionizing",
    "Jitterbugging",
    "Julienning",
    "Kneading",
    "Leavening",
    "Levitating",
    "Lollygagging",
    "Manifesting",
    "Marinating",
    "Meandering",
    "Metamorphosing",
    "Misting",
    "Moonwalking",
    "Moseying",
    "Mulling",
    "Mustering",
    "Musing",
    "Nebulizing",
    "Nesting",
    "Newspapering",
    "Noodling",
    "Nucleating",
    "Orbiting",
    "Orchestrating",
    "Osmosing",
    "Perambulating",
    "Percolating",
    "Perusing",
    "Philosophising",
    "Photosynthesizing",
    "Pollinating",
    "Pondering",
    "Pontificating",
    "Pouncing",
    "Precipitating",
    "Prestidigitating",
    "Processing",
    "Proofing",
    "Propagating",
    "Puttering",
    "Puzzling",
    "Quantumizing",
    "Razzle-dazzling",
    "Razzmatazzing",
    "Recombobulating",
    "Reticulating",
    "Roosting",
    "Ruminating",
    "Sautéing",
    "Scampering",
    "Schlepping",
    "Scurrying",
    "Seasoning",
    "Shenaniganing",
    "Shimmying",
    "Simmering",
    "Skedaddling",
    "Sketching",
    "Slithering",
    "Smooshing",
    "Sock-hopping",
    "Spelunking",
    "Spinning",
    "Sprouting",
    "Stewing",
    "Sublimating",
    "Swirling",
    "Swooping",
    "Symbioting",
    "Synthesizing",
    "Tempering",
    "Thinking",
    "Thundering",
    "Tinkering",
    "Tomfoolering",
    "Topsy-turvying",
    "Transfiguring",
    "Transmuting",
    "Twisting",
    "Undulating",
    "Unfurling",
    "Unravelling",
    "Vibing",
    "Waddling",
    "Wandering",
    "Warping",
    "Whatchamacalliting",
    "Whirlpooling",
    "Whirring",
    "Whisking",
    "Wibbling",
    "Working",
    "Wrangling",
    "Zesting",
    "Zigzagging",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpinnerMode {
    Requesting,
    Reasoning,
    LiveResponse,
    ToolUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpinnerPlatform {
    Macos,
    WindowsLinux,
    Ghostty,
}

#[derive(Debug, Clone, Default)]
struct SpinnerState {
    active: bool,
    started_at_ms: u64,
    verb: String,
    assistant_characters: usize,
    last_output_at_ms: u64,
    reasoning_started_at_ms: Option<u64>,
    thinking_until_ms: Option<u64>,
    thought_until_ms: Option<u64>,
    thought_duration_ms: u64,
    displayed_characters: usize,
    last_advance_at_ms: u64,
}

fn next_screen_namespace() -> u64 {
    NEXT_SCREEN_NAMESPACE.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AnsiStreamId {
    Assistant(String),
    Reasoning(String),
    ToolOutput(String),
}

#[derive(Debug, Default)]
pub struct App {
    /// Actions queued from the command line (`--continue`, initial prompt), run once at startup.
    startup_actions: VecDeque<UiAction>,
    /// A program to run in the foreground with the TUI suspended (`/login`).
    external_command: Option<Vec<String>>,
    plan_mode: bool,
    /// Submitted prompts for Up/Down recall, and the entry being shown.
    prompt_history: Vec<String>,
    history_cursor: Option<usize>,
    entries: Vec<ChatEntry>,
    entry_ids: Vec<String>,
    screen_namespace: u64,
    next_entry_sequence: u64,
    pending_screen_changes: VecDeque<ScreenChange>,
    pending_user_messages: VecDeque<String>,
    working_directory: PathBuf,
    show_startup_surface: bool,
    session_id: Option<String>,
    status: StatusState,
    input: InputEditor,
    pending_approvals: VecDeque<ApprovalRequest>,
    picker: Option<PickerKind>,
    picker_window_start: usize,
    sessions: Vec<SessionMetadata>,
    models: Vec<Model>,
    agents: Vec<AgentInfo>,
    active_agent: Option<String>,
    open_agent_launch: Option<usize>,
    local_model_ids: HashSet<String>,
    selected_item: usize,
    picker_reasoning_effort: Option<String>,
    picker_context_tier: Option<String>,
    toolset: Toolset,
    picker_toolset: Toolset,
    skill_catalog: SkillCatalog,
    skill_selection: SkillSelection,
    picker_skill_selection: SkillSelection,
    completion: Option<CompletionState>,
    fleet_active: bool,
    todos: Option<TodoSnapshot>,
    show_todos: bool,
    show_context: bool,
    context_expanded: bool,
    context_scroll: u16,
    context_scroll_limit: std::cell::Cell<u16>,
    todo_refresh_requested: bool,
    context_warning_suppressed: bool,
    observed_compactions: Option<i64>,
    reconnecting: bool,
    blocked: bool,
    show_internals: bool,
    transcript_expanded: bool,
    assistant_live_ids: HashSet<String>,
    reasoning_live_ids: HashSet<String>,
    ansi_streams: HashMap<AnsiStreamId, AnsiSanitizer>,
    animation_started_at: Option<Instant>,
    spinner: SpinnerState,
    spinner_turn: u64,
    turn_started_at_ms: Option<u64>,
    spinner_override: Option<String>,
    reduced_motion: bool,
    should_quit: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunLoopSchedule {
    animation_tick: Option<Duration>,
    redraw: bool,
}

impl RunLoopSchedule {
    fn for_app(app: &App, state_changed: bool) -> Self {
        let animation_tick = (!app.reduced_motion && app.spinner_visible())
            .then_some(Duration::from_millis(SPINNER_TICK_MS));
        Self {
            animation_tick,
            redraw: state_changed || animation_tick.is_some(),
        }
    }

    async fn wait_for_animation_tick(self) {
        match self.animation_tick {
            Some(tick) => tokio::time::sleep(tick).await,
            None => pending().await,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendPath {
    Fleet,
    Single,
}

async fn send_with_fleet_fallback<
    FleetStart,
    FleetFuture,
    SingleStart,
    SingleFuture,
    Error,
    IsTransportFailure,
>(
    prompt: String,
    fleet_start: FleetStart,
    single_start: SingleStart,
    is_transport_failure: IsTransportFailure,
) -> Result<SendPath, Error>
where
    FleetStart: FnOnce(FleetStartRequest) -> FleetFuture,
    FleetFuture: Future<Output = Result<FleetStartResult, Error>>,
    SingleStart: FnOnce(String) -> SingleFuture,
    SingleFuture: Future<Output = Result<(), Error>>,
    IsTransportFailure: Fn(&Error) -> bool,
{
    let mut request = FleetStartRequest::default();
    request.prompt = Some(prompt.clone());
    match fleet_start(request).await {
        Ok(result) if result.started => Ok(SendPath::Fleet),
        Err(error) if is_transport_failure(&error) => Err(error),
        Ok(_) | Err(_) => {
            single_start(prompt).await?;
            Ok(SendPath::Single)
        }
    }
}

impl App {
    pub fn new(model: Option<String>) -> Self {
        let mut app = Self {
            startup_actions: VecDeque::new(),
            external_command: None,
            plan_mode: false,
            prompt_history: Vec::new(),
            history_cursor: None,
            status: StatusState {
                model,
                ..StatusState::default()
            },
            working_directory: std::env::current_dir().unwrap_or_default(),
            animation_started_at: Some(Instant::now()),
            ..Self::default()
        };
        app.screen_namespace = next_screen_namespace();
        app.show_startup_surface = true;
        app
    }

    pub fn new_with_working_directory(model: Option<String>, working_directory: &Path) -> Self {
        let mut app = Self::new(model);
        app.working_directory = working_directory.to_path_buf();
        app
    }

    pub fn entries(&self) -> &[ChatEntry] {
        &self.entries
    }

    pub fn animation_elapsed_ms(&self) -> u64 {
        self.animation_started_at
            .map(|started_at| started_at.elapsed().as_millis() as u64)
            .unwrap_or_default()
    }

    pub fn set_reduced_motion(&mut self, reduced_motion: bool) {
        self.reduced_motion = reduced_motion;
        if reduced_motion {
            self.spinner.displayed_characters = self.spinner.assistant_characters;
        }
    }

    pub fn reduced_motion(&self) -> bool {
        self.reduced_motion
    }

    pub fn set_spinner_override(&mut self, override_message: Option<String>) {
        self.spinner_override = override_message;
    }

    fn spinner_visible(&self) -> bool {
        self.status.busy && self.spinner.active
    }

    fn spinner_mode(&self) -> SpinnerMode {
        if self.has_active_tool() {
            SpinnerMode::ToolUse
        } else if !self.reasoning_live_ids.is_empty() {
            SpinnerMode::Reasoning
        } else if !self.assistant_live_ids.is_empty() {
            SpinnerMode::LiveResponse
        } else {
            SpinnerMode::Requesting
        }
    }

    fn has_active_tool(&self) -> bool {
        self.entries.iter().any(|entry| {
            matches!(
                entry,
                ChatEntry::Tool {
                    state: ToolCallState::Queued | ToolCallState::Running,
                    ..
                } | ChatEntry::Subagent {
                    status: SubagentStatus::Running,
                    ..
                }
            )
        })
    }

    fn spinner_elapsed_ms(&self, animation_elapsed_ms: u64) -> u64 {
        animation_elapsed_ms.saturating_sub(self.spinner.started_at_ms)
    }

    fn start_spinner_turn(&mut self, prompt: &str) {
        self.spinner_turn = self.spinner_turn.wrapping_add(1);
        let started_at_ms = self.animation_elapsed_ms();
        self.turn_started_at_ms = Some(started_at_ms);
        let verb = self
            .spinner_override
            .as_deref()
            .and_then(normalize_spinner_verb)
            .or_else(|| self.active_todo_spinner_verb())
            .unwrap_or_else(|| builtin_spinner_verb(self.spinner_turn, prompt).to_string());
        self.spinner = SpinnerState {
            active: true,
            started_at_ms,
            verb: format!("{verb}…"),
            last_output_at_ms: started_at_ms,
            last_advance_at_ms: started_at_ms,
            ..SpinnerState::default()
        };
    }

    fn clear_spinner(&mut self) {
        self.spinner = SpinnerState::default();
    }

    fn active_todo_spinner_verb(&self) -> Option<String> {
        let todos = self.todos.as_ref()?;
        todos
            .rows
            .iter()
            .find(|row| is_in_progress_todo_status(&row.status))
            .and_then(|row| {
                normalize_spinner_verb(&row.description)
                    .or_else(|| normalize_spinner_verb(&row.title))
            })
    }

    fn note_assistant_output(&mut self, content: &str) {
        if !self.spinner.active || content.is_empty() {
            return;
        }
        self.spinner.assistant_characters += content.encode_utf16().count();
        self.spinner.last_output_at_ms = self.animation_elapsed_ms();
        if self.reduced_motion {
            self.spinner.displayed_characters = self.spinner.assistant_characters;
        }
    }

    fn note_reasoning_started(&mut self) {
        if self.spinner.active && self.spinner.reasoning_started_at_ms.is_none() {
            self.spinner.reasoning_started_at_ms = Some(self.animation_elapsed_ms());
        }
    }

    fn note_reasoning_finished(&mut self) {
        let Some(started_at_ms) = self.spinner.reasoning_started_at_ms.take() else {
            return;
        };
        let now = self.animation_elapsed_ms();
        let duration = now.saturating_sub(started_at_ms);
        let thinking_until_ms = now.max(started_at_ms.saturating_add(SPINNER_THINKING_MIN_MS));
        self.spinner.thinking_until_ms = Some(thinking_until_ms);
        self.spinner.thought_until_ms = Some(thinking_until_ms + SPINNER_THOUGHT_HOLD_MS);
        self.spinner.thought_duration_ms = duration;
    }

    fn advance_spinner(&mut self, animation_elapsed_ms: u64) {
        if !self.spinner_visible() {
            return;
        }
        if self.spinner_mode() == SpinnerMode::ToolUse {
            self.spinner.last_output_at_ms = animation_elapsed_ms;
        }
        if animation_elapsed_ms <= self.spinner.last_advance_at_ms {
            return;
        }
        let target_characters = self.spinner.assistant_characters;
        if self.reduced_motion {
            self.spinner.displayed_characters = target_characters;
            self.spinner.last_advance_at_ms = animation_elapsed_ms;
            return;
        }

        let ticks =
            ((animation_elapsed_ms - self.spinner.last_advance_at_ms) / SPINNER_TICK_MS).min(128);
        for _ in 0..ticks {
            let gap = target_characters.saturating_sub(self.spinner.displayed_characters);
            if gap == 0 {
                break;
            }
            let increment = if gap < 70 {
                3usize
            } else if gap < 200 {
                ((gap as f64 * 0.15).ceil() as usize).max(8)
            } else {
                50usize
            };
            self.spinner.displayed_characters = self
                .spinner
                .displayed_characters
                .saturating_add(increment)
                .min(target_characters);
        }
        self.spinner.last_advance_at_ms = animation_elapsed_ms;
    }

    pub fn take_screen_changes(&mut self) -> Vec<ScreenChange> {
        self.pending_screen_changes.drain(..).collect()
    }

    fn allocate_entry_id(&mut self) -> String {
        if self.screen_namespace == 0 {
            self.screen_namespace = next_screen_namespace();
        }
        let id = format!(
            "screen-{}-{}",
            self.screen_namespace, self.next_entry_sequence
        );
        self.next_entry_sequence += 1;
        id
    }

    fn push_entry(&mut self, entry: ChatEntry) {
        self.open_agent_launch =
            matches!(entry, ChatEntry::AgentLaunch(_)).then_some(self.entries.len());
        let id = self.allocate_entry_id();
        self.entries.push(entry);
        self.entry_ids.push(id);
        self.queue_screen_change(self.entries.len() - 1);
    }

    fn screen_entry_at(&self, index: usize) -> Option<ScreenEntry> {
        let entry = self.entries.get(index)?;
        let (kind, completed) = match entry {
            ChatEntry::User(_) => (LiveEntryKind::User, true),
            ChatEntry::Diagnostic(_) => return None,
            ChatEntry::Banner { .. } => (LiveEntryKind::Other, true),
            ChatEntry::Assistant {
                message_id,
                agent_id,
                ..
            } => (
                if agent_id.is_some() {
                    LiveEntryKind::AssistantNested
                } else {
                    LiveEntryKind::Assistant
                },
                !self.assistant_live_ids.contains(message_id),
            ),
            ChatEntry::Reasoning { reasoning_id, .. } => (
                LiveEntryKind::Other,
                !self.reasoning_live_ids.contains(reasoning_id),
            ),
            ChatEntry::Tool {
                state,
                unknown,
                agent_id,
                ..
            } => (
                if agent_id.is_some() {
                    LiveEntryKind::ToolNested
                } else {
                    LiveEntryKind::Tool
                },
                !matches!(state, ToolCallState::Queued | ToolCallState::Running) || *unknown,
            ),
            ChatEntry::ToolProgress { agent_id, .. } => (
                if agent_id.is_some() {
                    LiveEntryKind::ToolNested
                } else {
                    LiveEntryKind::Tool
                },
                false,
            ),
            ChatEntry::ToolResult { agent_id, .. } => (
                if agent_id.is_some() {
                    LiveEntryKind::ToolNested
                } else {
                    LiveEntryKind::Tool
                },
                true,
            ),
            ChatEntry::Subagent { status, .. } => (
                LiveEntryKind::Other,
                !matches!(status, SubagentStatus::Running),
            ),
            ChatEntry::Approval { status, .. } => (
                LiveEntryKind::Other,
                !matches!(status, ApprovalStatus::Pending),
            ),
            ChatEntry::LocalOutput(_) => (LiveEntryKind::Other, true),
            ChatEntry::AgentLaunch(agents) => (
                LiveEntryKind::Tool,
                !agents.iter().any(|agent| {
                    matches!(agent.state, ToolCallState::Queued | ToolCallState::Running)
                }),
            ),
            ChatEntry::Completed(None) => return None,
            ChatEntry::Completed(Some(_)) => (LiveEntryKind::Other, true),
        };
        let payload = entry_payload(entry, self.show_internals, self.transcript_expanded)?;
        Some(ScreenEntry::with_payload(
            self.entry_ids[index].clone(),
            kind,
            payload,
            completed,
        ))
    }

    fn queue_screen_change(&mut self, index: usize) {
        let id = self.entry_ids[index].clone();
        if let Some(entry) = self.screen_entry_at(index) {
            self.pending_screen_changes
                .push_back(ScreenChange::Upsert(entry));
        } else {
            self.pending_screen_changes
                .push_back(ScreenChange::Remove(id));
        }
    }

    fn queue_all_screen_changes(&mut self) {
        for index in 0..self.entries.len() {
            self.queue_screen_change(index);
        }
    }

    pub fn status(&self) -> &StatusState {
        &self.status
    }

    pub fn input(&self) -> &str {
        self.input.text()
    }

    pub fn transcript_expanded(&self) -> bool {
        self.transcript_expanded
    }

    fn input_cursor_byte_offset(&self) -> usize {
        self.input.cursor_byte_offset()
    }

    pub fn pending_approval(&self) -> Option<&ApprovalRequest> {
        self.pending_approvals.front()
    }

    pub fn modal_is_open(&self) -> bool {
        self.picker.is_some()
    }

    fn todos_visible(&self) -> bool {
        self.show_todos
    }

    pub fn picker_is_open(&self) -> bool {
        self.picker.is_some()
    }

    pub fn toolset(&self) -> Toolset {
        self.toolset
    }

    pub fn set_toolset(&mut self, toolset: Toolset) {
        self.toolset = toolset;
        self.picker_toolset = toolset;
    }

    pub fn set_model(&mut self, model: Option<String>) {
        if self.status.model != model {
            self.status.context_attribution = None;
            self.status.context_refresh_failed = false;
        }
        self.status.model = model;
    }

    fn clear_context_usage(&mut self) {
        self.status.usage = None;
        self.status.context_attribution = None;
        self.reset_context_warning_state();
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        let session_id = sanitize_plain(&session_id.into());
        if self.session_id.as_deref() != Some(&session_id) {
            self.status.usage = None;
            self.status.usage_metrics = None;
            self.status.context_attribution = None;
            self.status.context_refresh_failed = false;
            self.status.usage_metrics_refresh_failed = false;
            self.reset_context_warning_state();
        }
        self.session_id = Some(session_id);
    }

    pub fn open_tool_picker(&mut self) {
        self.picker_toolset = self.toolset;
        self.open_picker(PickerKind::Tools);
    }

    pub fn set_skill_catalog(&mut self, catalog: SkillCatalog) {
        self.skill_catalog = catalog;
        self.picker_skill_selection = self.skill_selection.clone();
        self.refresh_completion();
    }

    pub fn set_skill_selection(&mut self, selection: SkillSelection) {
        self.skill_selection = SkillSelection::from_names(
            &self.skill_catalog,
            selection.selected_names().iter().map(String::as_str),
        );
        self.picker_skill_selection = self.skill_selection.clone();
    }

    pub fn skill_selection(&self) -> &SkillSelection {
        &self.skill_selection
    }

    pub fn open_skill_picker(&mut self) {
        self.picker_skill_selection = self.skill_selection.clone();
        self.open_picker(PickerKind::Skills);
    }

    fn open_picker(&mut self, picker: PickerKind) {
        if !matches!(picker, PickerKind::Approval) && self.pending_approval().is_some() {
            return;
        }
        self.picker = Some(picker);
        self.picker_window_start = 0;
        self.selected_item = if matches!(picker, PickerKind::Models) {
            self.selected_item
        } else {
            0
        };
        self.completion = None;
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionMetadata>) {
        self.sessions = sessions;
        self.selected_item = 0;
        self.completion = None;
        self.open_picker(PickerKind::Sessions);
    }

    pub fn set_models(&mut self, models: Vec<Model>) {
        self.models = models;
        self.selected_item = self
            .status
            .model
            .as_ref()
            .and_then(|active| self.models.iter().position(|model| &model.id == active))
            .unwrap_or(0);
        self.reset_picker_options();
        self.completion = None;
        self.open_picker(PickerKind::Models);
    }

    pub fn set_agents(&mut self, agents: Vec<AgentInfo>, active: Option<String>) {
        self.agents = agents
            .into_iter()
            .filter(|agent| agent.user_invocable != Some(false))
            .collect();
        self.active_agent = active;
        self.open_picker(PickerKind::Agents);
        self.selected_item = self
            .agents
            .iter()
            .position(|agent| Some(&agent.id) == self.active_agent.as_ref())
            .map(|index| index + 1)
            .unwrap_or(0);
    }

    pub fn preload_models(&mut self, models: Vec<Model>) {
        self.models = models;
    }

    pub fn set_local_model_ids<I>(&mut self, model_ids: I)
    where
        I: IntoIterator<Item = String>,
    {
        self.local_model_ids = model_ids.into_iter().collect();
    }

    pub fn set_usage(
        &mut self,
        metrics: UsageMetricsSnapshot,
        context_attribution: Option<ContextAttributionSnapshot>,
    ) {
        self.set_usage_snapshot(metrics, context_attribution);
        self.dismiss_startup_surface();
        self.show_context = true;
        self.context_scroll = 0;
    }

    fn set_usage_snapshot(
        &mut self,
        metrics: UsageMetricsSnapshot,
        context_attribution: Option<ContextAttributionSnapshot>,
    ) {
        self.set_usage_metrics(metrics);
        self.set_context_attribution(context_attribution);
    }

    fn observe_context_attribution(&mut self, context: Option<&ContextAttributionSnapshot>) {
        let Some(context) = context else {
            return;
        };
        if self
            .observed_compactions
            .is_some_and(|observed| context.compactions > observed)
        {
            self.context_warning_suppressed = true;
        }
        self.observed_compactions = Some(context.compactions);
    }

    pub fn set_usage_metrics(&mut self, metrics: UsageMetricsSnapshot) {
        self.status.usage_metrics = Some(metrics);
        self.status.usage_metrics_refresh_failed = false;
    }

    pub fn set_context_attribution(&mut self, context: Option<ContextAttributionSnapshot>) {
        self.observe_context_attribution(context.as_ref());
        self.status.context_attribution = context;
        self.status.context_refresh_failed = false;
    }

    pub fn set_reasoning_effort(&mut self, reasoning_effort: Option<String>) {
        self.status.reasoning_effort = reasoning_effort;
    }

    pub fn set_fleet_active(&mut self, active: bool) {
        self.fleet_active = active;
        if active {
            self.todos = None;
            self.show_todos = false;
            self.todo_refresh_requested = false;
        } else {
            self.show_todos = false;
        }
        self.close_picker();
    }

    pub fn set_todos(&mut self, todos: TodoSnapshot) {
        self.todos = Some(todos);
        self.show_todos = true;
        self.todo_refresh_requested = false;
    }

    pub fn take_todo_refresh_request(&mut self) -> bool {
        std::mem::take(&mut self.todo_refresh_requested)
    }

    pub fn set_reconnecting(&mut self, reconnecting: bool) {
        self.reconnecting = reconnecting;
        if reconnecting {
            self.ansi_streams.clear();
        }
    }

    fn sanitize_streamed_ansi(&mut self, stream_id: AnsiStreamId, content: &str) -> String {
        self.ansi_streams
            .entry(stream_id)
            .or_default()
            .push(content)
    }

    fn sanitize_streamed_plain(&mut self, stream_id: AnsiStreamId, content: &str) -> String {
        let sanitized = self.sanitize_streamed_ansi(stream_id, content);
        plain_from_sanitized(&sanitized)
    }

    fn finish_ansi_stream(&mut self, stream_id: AnsiStreamId) {
        if let Some(mut sanitizer) = self.ansi_streams.remove(&stream_id) {
            let _ = sanitizer.finish();
        }
    }

    fn reset_ansi_streams(&mut self) {
        self.ansi_streams.clear();
    }

    pub fn mark_in_flight_tools_unknown(&mut self) {
        for index in 0..self.entries.len() {
            let tool_call_id = match self.entries.get(index) {
                Some(ChatEntry::Tool {
                    tool_call_id,
                    success: None,
                    ..
                }) => Some(tool_call_id.clone()),
                _ => None,
            };
            if let Some(tool_call_id) = tool_call_id {
                self.finish_ansi_stream(AnsiStreamId::ToolOutput(tool_call_id));
                if let ChatEntry::Tool { state, unknown, .. } = &mut self.entries[index] {
                    *state = ToolCallState::Unknown;
                    *unknown = true;
                    self.queue_screen_change(index);
                }
            }
        }
    }

    fn close_picker(&mut self) {
        self.picker = None;
        self.picker_window_start = 0;
        self.selected_item = 0;
        self.reset_picker_options();
    }

    fn add_local_output(&mut self, message: impl Into<String>) {
        let message = sanitize_plain(&message.into());
        self.push_entry(ChatEntry::LocalOutput(vec![Line::from(message)]));
    }

    fn add_local_output_lines(&mut self, lines: Vec<Line<'static>>) {
        self.push_entry(ChatEntry::LocalOutput(lines));
    }

    fn add_local_command(&mut self, command: &str) {
        self.push_entry(ChatEntry::User(sanitize_plain(command)));
    }

    fn cancel_picker(&mut self) {
        let outcome = match self.picker {
            Some(PickerKind::Sessions) => Some("Kept current session".to_string()),
            Some(PickerKind::Models) => {
                let model = self
                    .status
                    .model
                    .as_deref()
                    .and_then(|model_id| {
                        self.models
                            .iter()
                            .find(|model| model.id == model_id)
                            .map(|model| sanitize_plain(&model.name))
                    })
                    .or_else(|| self.status.model.as_deref().map(sanitize_plain))
                    .unwrap_or_else(|| "auto".to_string());
                Some(model_selection_message(
                    "Kept model as",
                    &model,
                    self.status.reasoning_effort.as_deref(),
                ))
            }
            Some(PickerKind::Agents) => Some("Kept current agent".to_string()),
            Some(PickerKind::Tools) => Some(format!(
                "Kept tools: {}/{} enabled",
                self.toolset.len(),
                TOOL_COUNT
            )),
            Some(PickerKind::Skills) => Some(format!(
                "Kept skills: {} enabled",
                self.skill_selection.len()
            )),
            Some(PickerKind::Approval) | None => None,
        };
        self.close_picker();
        if let Some(outcome) = outcome {
            self.add_local_output(outcome);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let item_count = match self.picker {
            Some(PickerKind::Sessions) => self.sessions.len(),
            Some(PickerKind::Models) => self.models.len(),
            Some(PickerKind::Agents) => self.agents.len() + 1,
            Some(PickerKind::Tools) => TOOL_COUNT,
            Some(PickerKind::Skills) => self.skill_catalog.skills().len(),
            Some(PickerKind::Approval) => self.approval_choice_count(),
            None => 0,
        };
        if item_count == 0 {
            return;
        }
        let previous = self.selected_item;
        self.selected_item =
            (self.selected_item as isize + delta).rem_euclid(item_count as isize) as usize;
        self.adjust_picker_window(previous, MAX_PICKER_ROWS);
        if matches!(self.picker, Some(PickerKind::Models)) && self.selected_item != previous {
            self.reset_picker_options();
        }
    }

    fn adjust_picker_window(&mut self, previous: usize, visible_rows: usize) {
        let visible_rows = visible_rows.max(1);
        if self.selected_item < self.picker_window_start {
            self.picker_window_start = self.selected_item;
        } else if self.selected_item >= self.picker_window_start + visible_rows {
            self.picker_window_start = self.selected_item + 1 - visible_rows;
        }
        if self.selected_item < previous && previous == 0 {
            self.picker_window_start = 0;
        }
    }

    fn reset_picker_options(&mut self) {
        self.picker_reasoning_effort = None;
        self.picker_context_tier = None;
    }

    fn is_local_model(&self, model_id: &str) -> bool {
        self.local_model_ids.contains(model_id)
    }

    fn cycle_picker_option(&mut self, mut reasoning: bool) {
        let Some(model) = self.models.get(self.selected_item) else {
            return;
        };
        let reasoning_available = model
            .supported_reasoning_efforts
            .as_ref()
            .is_some_and(|values| !values.is_empty());
        let context_values: Vec<_> = crate::config::supported_context_tiers(model)
            .into_iter()
            .filter(|tier| matches!(tier.as_str(), "default" | "long_context"))
            .collect();
        if reasoning && !reasoning_available && !context_values.is_empty() {
            reasoning = false;
        } else if !reasoning && context_values.is_empty() && reasoning_available {
            reasoning = true;
        }
        let mut values = vec![None];
        if reasoning {
            values.extend(
                model
                    .supported_reasoning_efforts
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .map(Some),
            );
        } else {
            values.extend(context_values.into_iter().map(Some));
        }

        let current = if reasoning {
            self.picker_reasoning_effort.clone()
        } else {
            self.picker_context_tier.clone()
        };
        let current_index = values
            .iter()
            .position(|value| value == &current)
            .unwrap_or(0);
        let next = values[(current_index + 1) % values.len()].clone();
        if reasoning {
            self.picker_reasoning_effort = next;
        } else {
            self.picker_context_tier = next;
        }
    }

    fn choose_selected(&mut self) -> UiAction {
        let action = match self.picker {
            Some(PickerKind::Sessions) => self
                .sessions
                .get(self.selected_item)
                .map(|session| UiAction::Resume(session.session_id.clone())),
            Some(PickerKind::Models) => self.models.get(self.selected_item).map(|model| {
                UiAction::SwitchModel(ModelSelection {
                    model: model.id.clone(),
                    reasoning_effort: self.picker_reasoning_effort.clone(),
                    context_tier: self.picker_context_tier.clone(),
                })
            }),
            Some(PickerKind::Agents) => Some(UiAction::SelectAgent(
                self.selected_item
                    .checked_sub(1)
                    .and_then(|index| self.agents.get(index).map(|agent| agent.id.clone())),
            )),
            Some(PickerKind::Tools) => Some(UiAction::ApplyToolset(self.picker_toolset)),
            Some(PickerKind::Skills) => {
                Some(UiAction::ApplySkills(self.picker_skill_selection.clone()))
            }
            Some(PickerKind::Approval) => return self.approval_action_for_selection(),
            None => None,
        };
        self.close_picker();
        action.unwrap_or(UiAction::None)
    }

    fn toggle_selected_tool(&mut self) {
        if matches!(self.picker, Some(PickerKind::Tools)) {
            let _ = self.picker_toolset.toggle_at(self.selected_item);
        }
    }

    fn choose_shell_only(&mut self) {
        if matches!(self.picker, Some(PickerKind::Tools)) {
            self.picker_toolset = Toolset::shell_only();
        }
    }

    fn choose_all_tools(&mut self) {
        if matches!(self.picker, Some(PickerKind::Tools)) {
            self.picker_toolset = Toolset::all();
        }
    }

    fn toggle_selected_skill(&mut self) {
        if let Some(skill) = self.skill_catalog.skills().get(self.selected_item) {
            self.picker_skill_selection
                .toggle(&self.skill_catalog, &skill.name);
        }
    }

    fn choose_no_skills(&mut self) {
        if matches!(self.picker, Some(PickerKind::Skills)) {
            self.picker_skill_selection.clear();
        }
    }

    fn choose_all_skills(&mut self) {
        if matches!(self.picker, Some(PickerKind::Skills)) {
            self.picker_skill_selection.select_all(&self.skill_catalog);
        }
    }

    fn approval_choice_count(&self) -> usize {
        if self
            .pending_approval()
            .is_some_and(|request| request.category.supports_trust())
        {
            3
        } else if self.pending_approval().is_some() {
            2
        } else {
            0
        }
    }

    fn approval_action_for_selection(&self) -> UiAction {
        let decision = match self.selected_item {
            0 => ApprovalDecision::ApproveOnce,
            1 => ApprovalDecision::Deny,
            2 if self
                .pending_approval()
                .is_some_and(|request| request.category.supports_trust()) =>
            {
                ApprovalDecision::Trust
            }
            _ => return UiAction::None,
        };
        UiAction::Approval(decision)
    }

    fn toolset_change_is_blocked(&self) -> bool {
        self.blocked || self.reconnecting || self.status.busy || self.pending_approval().is_some()
    }

    fn skill_selection_change_is_blocked(&self) -> bool {
        self.blocked || self.reconnecting || self.status.busy || self.pending_approval().is_some()
    }

    pub fn enqueue_approval(&mut self, request: ApprovalRequest) {
        self.pending_approvals.push_back(request);
        self.open_picker(PickerKind::Approval);
    }

    fn resolve_approval(&mut self, decision: ApprovalDecision) -> Option<ApprovalRequest> {
        let request = self.pending_approvals.pop_front()?;
        let status = match decision {
            ApprovalDecision::ApproveOnce => ApprovalStatus::ApprovedOnce,
            ApprovalDecision::Deny => ApprovalStatus::Denied,
            ApprovalDecision::Trust => ApprovalStatus::Trusted,
        };
        // An approved edit is shown by its `Update(path)` diff; like Claude, record nothing else.
        if request.category != crate::permissions::ApprovalCategory::Edit
            || status == ApprovalStatus::Denied
        {
            self.push_entry(approval_entry(&request, status));
        }
        if self.pending_approvals.is_empty() {
            self.close_picker();
        } else {
            self.open_picker(PickerKind::Approval);
        }
        Some(request)
    }

    fn reject_pending_approvals(&mut self) {
        while let Some(request) = self.pending_approvals.pop_front() {
            let entry = approval_entry(&request, ApprovalStatus::Denied);
            let _ = request.respond_to.send(ApprovalDecision::Deny);
            self.push_entry(entry);
        }
        self.close_picker();
    }

    pub fn push_input(&mut self, character: char) {
        self.input.insert_char(character);
        self.refresh_completion();
    }

    pub fn pop_input(&mut self) {
        self.input.backspace();
        self.refresh_completion();
    }

    fn insert_newline(&mut self) {
        self.input.insert_newline();
        self.refresh_completion();
    }

    fn insert_paste(&mut self, pasted: &str) {
        self.input.insert_paste(pasted);
        self.refresh_completion();
    }

    fn move_input_left(&mut self) {
        self.input.move_left();
        self.refresh_completion();
    }

    fn move_input_right(&mut self) {
        self.input.move_right();
        self.refresh_completion();
    }

    fn move_input_up(&mut self) {
        if self.input.cursor().0 == 0 && !self.prompt_history.is_empty() {
            let index = self
                .history_cursor
                .map_or(self.prompt_history.len() - 1, |index| {
                    index.saturating_sub(1)
                });
            self.show_history_entry(Some(index));
            return;
        }
        self.input.move_up();
        self.refresh_completion();
    }

    fn move_input_down(&mut self) {
        let last_line = self.input.text().matches('\n').count();
        if let (Some(index), true) = (self.history_cursor, self.input.cursor().0 == last_line) {
            let next = index + 1;
            self.show_history_entry((next < self.prompt_history.len()).then_some(next));
            return;
        }
        self.input.move_down();
        self.refresh_completion();
    }

    fn show_history_entry(&mut self, index: Option<usize>) {
        self.history_cursor = index;
        self.input.take();
        if let Some(entry) = index.and_then(|index| self.prompt_history.get(index)) {
            self.input.insert_paste(&entry.clone());
        }
        self.refresh_completion();
    }

    fn move_input_home(&mut self, all_lines: bool) {
        self.input.move_home(all_lines);
        self.refresh_completion();
    }

    fn move_input_end(&mut self, all_lines: bool) {
        self.input.move_end(all_lines);
        self.refresh_completion();
    }

    fn delete_input(&mut self) {
        self.input.delete();
        self.refresh_completion();
    }

    pub fn take_input(&mut self) -> String {
        self.completion = None;
        self.history_cursor = None;
        let input = self.input.take();
        if !input.trim().is_empty() && self.prompt_history.last() != Some(&input) {
            self.prompt_history.push(input.clone());
        }
        input
    }

    pub fn dismiss_startup_surface(&mut self) {
        self.show_startup_surface = false;
    }

    pub fn reset_for_new_conversation(&mut self) {
        self.dismiss_startup_surface();
        self.show_context = false;
        self.context_expanded = false;
        self.context_scroll = 0;
        self.context_scroll_limit.set(0);
        self.reject_pending_approvals();
        self.reset_screen_lifecycle();
        self.pending_user_messages.clear();
        self.input.clear();
        self.status.usage = None;
        self.status.usage_metrics = None;
        self.status.context_attribution = None;
        self.status.context_refresh_failed = false;
        self.status.usage_metrics_refresh_failed = false;
        self.reset_context_warning_state();
        self.status.busy = false;
        self.active_agent = None;
        self.open_agent_launch = None;
        self.close_picker();
        self.picker_reasoning_effort = None;
        self.picker_context_tier = None;
        self.picker_toolset = self.toolset;
        self.skill_selection.clear();
        self.picker_skill_selection.clear();
        self.completion = None;
        self.fleet_active = false;
        self.todos = None;
        self.todo_refresh_requested = false;
        self.reconnecting = false;
        self.blocked = false;
        self.transcript_expanded = false;
        self.assistant_live_ids.clear();
        self.reasoning_live_ids.clear();
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    pub fn add_user_message(&mut self, content: String) {
        let content = sanitize_plain(&content);
        self.context_warning_suppressed = false;
        self.start_spinner_turn(&content);
        self.pending_user_messages.push_back(content.clone());
        self.push_entry(ChatEntry::User(content));
        self.status.busy = true;
    }

    fn add_diagnostic(&mut self, message: impl Into<String>) {
        self.push_entry(ChatEntry::Diagnostic(sanitize_plain(&message.into())));
    }

    pub fn replace_history(&mut self, events: &[copilot_sdk::types::SessionEvent]) {
        self.dismiss_startup_surface();
        self.reset_screen_lifecycle();
        self.pending_user_messages.clear();
        self.assistant_live_ids.clear();
        self.reasoning_live_ids.clear();
        self.status.busy = false;
        self.status.usage = None;
        self.status.usage_metrics = None;
        self.status.context_attribution = None;
        self.status.context_refresh_failed = false;
        self.status.usage_metrics_refresh_failed = false;
        self.reset_context_warning_state();
        self.blocked = false;
        self.completion = None;
        for event in events {
            if let Some(update) = crate::events::event_update(event) {
                self.apply(update);
            }
        }
    }

    fn reset_screen_lifecycle(&mut self) {
        self.clear_spinner();
        self.entries.clear();
        self.entry_ids.clear();
        self.reset_ansi_streams();
        self.screen_namespace = next_screen_namespace();
        self.next_entry_sequence = 0;
        self.pending_screen_changes.clear();
        self.pending_screen_changes.push_back(ScreenChange::Reset);
    }

    fn reset_context_warning_state(&mut self) {
        self.context_warning_suppressed = false;
        self.observed_compactions = None;
    }

    pub fn apply(&mut self, update: EventUpdate) {
        // A launched agent's answer is already shown in its agent launch block
        // (from the task result), so skip the subagent's own message stream.
        if let EventUpdate::AssistantDelta {
            agent_id: Some(agent_id),
            ..
        }
        | EventUpdate::AssistantMessage {
            agent_id: Some(agent_id),
            ..
        }
        | EventUpdate::ReasoningDelta {
            agent_id: Some(agent_id),
            ..
        }
        | EventUpdate::Reasoning {
            agent_id: Some(agent_id),
            ..
        } = &update
        {
            if self.is_launched_agent(agent_id) {
                return;
            }
        }
        match update {
            EventUpdate::UserMessage { content } => {
                let content = sanitize_plain(&content);
                if let Some(pending) = self.pending_user_messages.pop_front() {
                    if let Some(index) = self
                        .entries
                        .iter()
                        .rev()
                        .position(
                            |entry| matches!(entry, ChatEntry::User(value) if value == &pending),
                        )
                        .map(|offset| self.entries.len() - 1 - offset)
                    {
                        if let ChatEntry::User(current) = &mut self.entries[index] {
                            *current = content;
                        }
                        self.queue_screen_change(index);
                    } else {
                        self.push_entry(ChatEntry::User(content));
                    }
                } else {
                    self.push_entry(ChatEntry::User(content));
                }
            }
            EventUpdate::AssistantDelta {
                message_id,
                content,
                agent_id,
            } => {
                let content = self
                    .sanitize_streamed_plain(AnsiStreamId::Assistant(message_id.clone()), &content);
                self.note_assistant_output(&content);
                self.assistant_live_ids.insert(message_id.clone());
                self.append_assistant(message_id, content, agent_id);
            }
            EventUpdate::AssistantMessage {
                message_id,
                content,
                agent_id,
            } => {
                self.finish_ansi_stream(AnsiStreamId::Assistant(message_id.clone()));
                self.assistant_live_ids.remove(&message_id);
                self.replace_assistant(message_id, sanitize_plain(&content), agent_id);
                if self.reasoning_live_ids.is_empty() && !self.has_active_tool() {
                    self.clear_spinner();
                }
            }
            EventUpdate::ReasoningDelta {
                reasoning_id,
                content,
                agent_id,
            } => {
                let was_idle = self.reasoning_live_ids.is_empty();
                let content = self.sanitize_streamed_plain(
                    AnsiStreamId::Reasoning(reasoning_id.clone()),
                    &content,
                );
                self.reasoning_live_ids.insert(reasoning_id.clone());
                if was_idle {
                    self.note_reasoning_started();
                }
                self.append_reasoning(reasoning_id, content, agent_id);
            }
            EventUpdate::Reasoning {
                reasoning_id,
                content,
                agent_id,
            } => {
                self.finish_ansi_stream(AnsiStreamId::Reasoning(reasoning_id.clone()));
                self.reasoning_live_ids.remove(&reasoning_id);
                if self.reasoning_live_ids.is_empty() {
                    self.note_reasoning_finished();
                }
                self.replace_reasoning(reasoning_id, sanitize_plain(&content), agent_id);
            }
            EventUpdate::ToolStarted {
                tool_call_id,
                tool_name,
                arguments,
                agent_id,
            } => {
                if agent_id.is_none()
                    && tool_name == "task"
                    && self.tool_header_index(&tool_call_id).is_none()
                {
                    self.launch_agent(tool_call_id, arguments);
                } else if agent_id
                    .as_deref()
                    .is_some_and(|agent_id| self.is_launched_agent(agent_id))
                {
                    // A launched agent's tool calls are summarized by its `Done (…)` row.
                } else if self.tool_header_index(&tool_call_id).is_none() {
                    self.finish_ansi_stream(AnsiStreamId::ToolOutput(tool_call_id.clone()));
                    let tool_name = sanitize_plain(&tool_name);
                    let arguments = arguments.map(|mut arguments| {
                        sanitize_json_value(&mut arguments);
                        arguments
                    });
                    let timeout = shell_timeout(arguments.as_ref());
                    let started_at = self.animation_elapsed_ms();
                    self.push_entry(ChatEntry::Tool {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        arguments,
                        success: None,
                        state: ToolCallState::Running,
                        unknown: false,
                        agent_id: agent_id.clone(),
                        started_at,
                        cwd: self.working_directory.clone(),
                    });
                    self.push_entry(ChatEntry::ToolProgress {
                        tool_call_id,
                        tool_name,
                        output: String::new(),
                        status: String::new(),
                        kind: ToolProgressKind::Tool,
                        agent_id,
                        started_at: Some(started_at),
                        timeout,
                    });
                }
            }
            EventUpdate::ToolOutput {
                tool_call_id,
                content,
                agent_id: _,
            } => {
                let Some(index) = self
                    .entries
                    .iter()
                    .position(|entry| matches!(entry, ChatEntry::ToolProgress { tool_call_id: id, .. } if id == &tool_call_id))
                else {
                    self.finish_ansi_stream(AnsiStreamId::ToolOutput(tool_call_id));
                    return;
                };
                let content = self.sanitize_streamed_ansi(
                    AnsiStreamId::ToolOutput(tool_call_id.clone()),
                    &content,
                );
                if let ChatEntry::ToolProgress {
                    output: current, ..
                } = &mut self.entries[index]
                {
                    current.push_str(&content);
                }
                self.queue_screen_change(index);
            }
            EventUpdate::ToolProgress {
                tool_call_id,
                content,
                agent_id: _,
            } => {
                let Some(index) = self
                    .entries
                    .iter()
                    .position(|entry| matches!(entry, ChatEntry::ToolProgress { tool_call_id: id, .. } if id == &tool_call_id))
                else {
                    self.finish_ansi_stream(AnsiStreamId::ToolOutput(tool_call_id));
                    return;
                };
                let content = sanitize_ansi(&content);
                if let ChatEntry::ToolProgress {
                    status: current, ..
                } = &mut self.entries[index]
                {
                    *current = content;
                }
                self.queue_screen_change(index);
            }
            EventUpdate::ToolCompleted {
                tool_call_id,
                success,
                message,
                agent_id: _,
                shell_completion,
            } => self.complete_tool(tool_call_id, success, message, shell_completion, false),
            EventUpdate::ToolCancelled {
                tool_call_id,
                message,
                agent_id: _,
            } => self.complete_tool(tool_call_id, false, message, None, true),
            EventUpdate::SubagentStarted {
                name,
                description,
                display_name,
                tool_call_id,
                agent_id,
            } if self.launched_agent_index(&tool_call_id).is_some() => {
                let _ = (name, description, display_name);
                if let Some((index, position)) = self.launched_agent_index(&tool_call_id) {
                    if let ChatEntry::AgentLaunch(agents) = &mut self.entries[index] {
                        agents[position].agent_id = agent_id;
                    }
                }
            }
            EventUpdate::SubagentStarted {
                name,
                description,
                display_name,
                tool_call_id,
                agent_id,
            } => self.push_entry(ChatEntry::Subagent {
                name,
                tool_call_id,
                description: sanitize_plain(&description),
                display_name: sanitize_plain(&display_name),
                status: SubagentStatus::Running,
                error: None,
                metrics: None,
                agent_id,
            }),
            EventUpdate::SubagentCompleted {
                tool_call_id,
                duration_ms,
                total_tool_calls,
                total_tokens,
                ..
            }
            | EventUpdate::SubagentFailed {
                tool_call_id,
                duration_ms,
                total_tool_calls,
                total_tokens,
                ..
            } if self.launched_agent_index(&tool_call_id).is_some() => {
                if let Some((index, position)) = self.launched_agent_index(&tool_call_id) {
                    if let ChatEntry::AgentLaunch(agents) = &mut self.entries[index] {
                        agents[position].metrics = Some(SubagentMetrics {
                            duration_ms,
                            total_tool_calls,
                            total_tokens,
                        });
                    }
                    self.queue_screen_change(index);
                }
            }
            EventUpdate::SubagentCompleted {
                name,
                tool_call_id,
                cancelled,
                duration_ms,
                total_tool_calls,
                total_tokens,
                agent_id,
            } => {
                if let Some(index) = self.subagent_index(&name, &tool_call_id, agent_id.as_deref())
                {
                    if let ChatEntry::Subagent {
                        status, metrics, ..
                    } = &mut self.entries[index]
                    {
                        *status = if cancelled {
                            SubagentStatus::Cancelled
                        } else {
                            SubagentStatus::Completed
                        };
                        *metrics = Some(SubagentMetrics {
                            duration_ms,
                            total_tool_calls,
                            total_tokens,
                        });
                    }
                    self.queue_screen_change(index);
                }
            }
            EventUpdate::SubagentFailed {
                name,
                tool_call_id,
                error,
                duration_ms,
                total_tool_calls,
                total_tokens,
                agent_id,
            } => {
                if let Some(index) = self.subagent_index(&name, &tool_call_id, agent_id.as_deref())
                {
                    if let ChatEntry::Subagent {
                        status,
                        error: current_error,
                        metrics,
                        ..
                    } = &mut self.entries[index]
                    {
                        *status = SubagentStatus::Failed;
                        *current_error = Some(sanitize_plain(&error));
                        *metrics = Some(SubagentMetrics {
                            duration_ms,
                            total_tool_calls,
                            total_tokens,
                        });
                    }
                    self.queue_screen_change(index);
                }
            }
            EventUpdate::ContextRefreshFailed => self.status.context_refresh_failed = true,
            EventUpdate::UsageMetricsRefreshFailed => {
                self.status.usage_metrics_refresh_failed = true
            }
            EventUpdate::Usage(usage) => {
                if self
                    .status
                    .usage
                    .as_ref()
                    .is_some_and(|previous| previous.token_limit != usage.token_limit)
                {
                    self.status.context_attribution = None;
                    self.status.context_refresh_failed = false;
                }
                self.status.usage = Some(usage);
            }
            EventUpdate::Banner {
                severity,
                message,
                url,
            } => {
                if severity == BannerSeverity::BlockingError {
                    self.blocked = true;
                    self.status.busy = false;
                    self.clear_spinner();
                    self.reject_pending_approvals();
                }
                self.push_entry(ChatEntry::Banner {
                    severity,
                    message: sanitize_plain(&message),
                    url: url.map(|url| sanitize_plain(&url)),
                });
            }
            EventUpdate::ModelChanged { model } => {
                if self.status.model.as_deref() != Some(&model) {
                    self.clear_context_usage();
                }
                self.status.model = Some(model);
            }
            EventUpdate::TodosChanged => {
                if self.fleet_active && self.show_todos {
                    self.todo_refresh_requested = true;
                }
            }
            EventUpdate::Idle | EventUpdate::TaskComplete => {
                self.reset_ansi_streams();
                let completed_indices = self
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| match entry {
                        ChatEntry::Assistant { message_id, .. }
                            if self.assistant_live_ids.contains(message_id) =>
                        {
                            Some(index)
                        }
                        ChatEntry::Reasoning { reasoning_id, .. }
                            if self.reasoning_live_ids.contains(reasoning_id) =>
                        {
                            Some(index)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                self.assistant_live_ids.clear();
                self.reasoning_live_ids.clear();
                self.set_fleet_active(false);
                self.status.busy = false;
                let summary = self.turn_started_at_ms.take().map(|started_at_ms| {
                    let elapsed = self.animation_elapsed_ms().saturating_sub(started_at_ms);
                    format!(
                        "{} for {}",
                        TURN_SUMMARY_VERBS[self.spinner_turn as usize % TURN_SUMMARY_VERBS.len()],
                        format_turn_duration(elapsed)
                    )
                });
                self.clear_spinner();
                for index in completed_indices {
                    self.queue_screen_change(index);
                }
                if !matches!(self.entries.last(), Some(ChatEntry::Completed(_))) {
                    self.push_entry(ChatEntry::Completed(summary));
                }
            }
        }
    }

    fn launch_agent(&mut self, tool_call_id: String, arguments: Option<serde_json::Value>) {
        let argument = |key: &str| {
            arguments
                .as_ref()
                .and_then(|arguments| arguments.get(key))
                .and_then(serde_json::Value::as_str)
                .map(sanitize_plain)
                .filter(|value| !value.trim().is_empty())
        };
        let agent = LaunchedAgent {
            tool_call_id,
            agent: argument("agent_type")
                .or_else(|| argument("name"))
                .unwrap_or_else(|| "agent".to_string()),
            description: argument("description").unwrap_or_default(),
            prompt: argument("prompt")
                .or_else(|| argument("description"))
                .unwrap_or_default(),
            state: ToolCallState::Running,
            error: None,
            response: None,
            agent_id: None,
            metrics: None,
        };
        match self.open_agent_launch {
            Some(index) if index + 1 == self.entries.len() => {
                if let ChatEntry::AgentLaunch(agents) = &mut self.entries[index] {
                    agents.push(agent);
                }
                self.queue_screen_change(index);
            }
            _ => self.push_entry(ChatEntry::AgentLaunch(vec![agent])),
        }
    }

    fn is_launched_agent(&self, agent_id: &str) -> bool {
        self.entries.iter().any(|entry| {
            matches!(entry, ChatEntry::AgentLaunch(agents)
                if agents.iter().any(|agent| agent.agent_id.as_deref() == Some(agent_id)))
        })
    }

    fn launched_agent_index(&self, tool_call_id: &str) -> Option<(usize, usize)> {
        self.entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, entry)| {
                let ChatEntry::AgentLaunch(agents) = entry else {
                    return None;
                };
                agents
                    .iter()
                    .position(|agent| agent.tool_call_id == tool_call_id)
                    .map(|position| (index, position))
            })
    }

    fn tool_header_index(&self, tool_call_id: &str) -> Option<usize> {
        self.entries.iter().position(|entry| {
            matches!(
                entry,
                ChatEntry::Tool {
                    tool_call_id: current,
                    ..
                } if current == tool_call_id
            )
        })
    }

    fn complete_tool(
        &mut self,
        tool_call_id: String,
        success: bool,
        message: Option<String>,
        shell_completion: Option<ShellCompletion>,
        cancelled: bool,
    ) {
        self.finish_ansi_stream(AnsiStreamId::ToolOutput(tool_call_id.clone()));
        if let Some((index, position)) = self.launched_agent_index(&tool_call_id) {
            if let ChatEntry::AgentLaunch(agents) = &mut self.entries[index] {
                let agent = &mut agents[position];
                agent.state = if cancelled {
                    ToolCallState::Cancelled
                } else if success {
                    ToolCallState::Success
                } else {
                    ToolCallState::Error
                };
                let message = message
                    .map(|message| sanitize_plain(&message))
                    .filter(|message| !message.trim().is_empty());
                if success {
                    agent.response = message;
                } else if !cancelled {
                    agent.error = message;
                }
            }
            self.queue_screen_change(index);
            return;
        }
        let Some(index) = self.tool_header_index(&tool_call_id) else {
            return;
        };
        let Some((tool_name, arguments, agent_id, cwd)) =
            self.entries.get(index).and_then(|entry| {
                let ChatEntry::Tool {
                    tool_name,
                    arguments,
                    agent_id,
                    state,
                    cwd,
                    ..
                } = entry
                else {
                    return None;
                };
                if matches!(
                    state,
                    ToolCallState::Success | ToolCallState::Error | ToolCallState::Cancelled
                ) {
                    return None;
                }
                Some((
                    tool_name.clone(),
                    arguments.clone(),
                    agent_id.clone(),
                    cwd.clone(),
                ))
            })
        else {
            return;
        };

        let shell_completion = shell_completion.map(sanitize_shell_completion);
        let partial_output = self.entries.iter().find_map(|entry| {
            let ChatEntry::ToolProgress {
                tool_call_id: current,
                output,
                ..
            } = entry
            else {
                return None;
            };
            (current == &tool_call_id && !output.is_empty()).then(|| output.clone())
        });
        let success = success
            && shell_completion
                .as_ref()
                .and_then(|completion| completion.exit.as_ref())
                .is_none_or(|exit| exit.exit_code == 0);

        if let ChatEntry::Tool {
            success: current_success,
            state,
            unknown,
            ..
        } = &mut self.entries[index]
        {
            *current_success = Some(success);
            *state = if cancelled {
                ToolCallState::Cancelled
            } else if success {
                ToolCallState::Success
            } else {
                ToolCallState::Error
            };
            *unknown = false;
        }
        self.queue_screen_change(index);

        for progress_index in (0..self.entries.len()).rev() {
            if matches!(
                self.entries.get(progress_index),
                Some(ChatEntry::ToolProgress {
                    tool_call_id: current,
                    ..
                }) if current == &tool_call_id
            ) {
                self.remove_entry_at(progress_index);
            }
        }

        self.push_entry(ChatEntry::ToolResult {
            tool_call_id,
            tool_name,
            arguments,
            content: message
                .map(|message| sanitize_ansi(&message))
                .unwrap_or_default(),
            partial_output,
            shell_completion,
            state: if cancelled {
                ToolResultState::Cancelled
            } else if success {
                ToolResultState::Success
            } else {
                ToolResultState::Error
            },
            agent_id,
            cwd,
        });
    }

    fn remove_entry_at(&mut self, index: usize) {
        if index >= self.entries.len() {
            return;
        }
        self.entries.remove(index);
        let id = self.entry_ids.remove(index);
        self.pending_screen_changes
            .push_back(ScreenChange::Remove(id));
    }

    fn subagent_index(
        &self,
        name: &str,
        tool_call_id: &str,
        agent_id: Option<&str>,
    ) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .rev()
            .find(|(_, entry)| {
                matches!(
                    entry,
                    ChatEntry::Subagent {
                        name: current,
                        tool_call_id: current_tool_call_id,
                        status: SubagentStatus::Running,
                        agent_id: current_agent,
                        ..
                    } if current == name
                        && current_tool_call_id == tool_call_id
                        && (agent_id.is_none() || current_agent.as_deref() == agent_id)
                )
            })
            .map(|(index, _)| index)
    }

    fn append_assistant(&mut self, message_id: String, content: String, agent_id: Option<String>) {
        if let Some(index) = self
            .entries
            .iter()
            .rev()
            .position(|entry| {
                matches!(entry, ChatEntry::Assistant { message_id: id, .. } if id == &message_id)
            })
            .map(|offset| self.entries.len() - 1 - offset)
        {
            if let ChatEntry::Assistant {
                content: current,
                ..
            } = &mut self.entries[index]
            {
                current.push_str(&content);
            }
            self.queue_screen_change(index);
        } else {
            self.push_entry(ChatEntry::Assistant {
                message_id,
                content,
                agent_id,
            });
        }
    }

    fn replace_assistant(&mut self, message_id: String, content: String, agent_id: Option<String>) {
        if let Some(index) = self
            .entries
            .iter()
            .rev()
            .position(|entry| {
                matches!(entry, ChatEntry::Assistant { message_id: id, .. } if id == &message_id)
            })
            .map(|offset| self.entries.len() - 1 - offset)
        {
            if let ChatEntry::Assistant {
                content: current,
                agent_id: current_agent,
                ..
            } = &mut self.entries[index]
            {
                *current = content;
                if current_agent.is_none() {
                    *current_agent = agent_id;
                }
            }
            self.queue_screen_change(index);
        } else {
            self.push_entry(ChatEntry::Assistant {
                message_id,
                content,
                agent_id,
            });
        }
    }

    fn append_reasoning(
        &mut self,
        reasoning_id: String,
        content: String,
        agent_id: Option<String>,
    ) {
        if let Some(index) = self
            .entries
            .iter()
            .rev()
            .position(|entry| {
                matches!(entry, ChatEntry::Reasoning { reasoning_id: id, .. } if id == &reasoning_id)
            })
            .map(|offset| self.entries.len() - 1 - offset)
        {
            if let ChatEntry::Reasoning {
                content: current,
                ..
            } = &mut self.entries[index]
            {
                current.push_str(&content);
            }
            self.queue_screen_change(index);
        } else {
            self.push_entry(ChatEntry::Reasoning {
                reasoning_id,
                content,
                agent_id,
            });
        }
    }

    fn replace_reasoning(
        &mut self,
        reasoning_id: String,
        content: String,
        agent_id: Option<String>,
    ) {
        if let Some(index) = self
            .entries
            .iter()
            .rev()
            .position(|entry| {
                matches!(entry, ChatEntry::Reasoning { reasoning_id: id, .. } if id == &reasoning_id)
            })
            .map(|offset| self.entries.len() - 1 - offset)
        {
            if let ChatEntry::Reasoning {
                content: current,
                agent_id: current_agent,
                ..
            } = &mut self.entries[index]
            {
                *current = content;
                if current_agent.is_none() {
                    *current_agent = agent_id;
                }
            }
            self.queue_screen_change(index);
        } else {
            self.push_entry(ChatEntry::Reasoning {
                reasoning_id,
                content,
                agent_id,
            });
        }
    }

    fn refresh_completion(&mut self) {
        let Some((token_start, token_end, prefix_end)) =
            slash_command_context(self.input(), self.input_cursor_byte_offset())
        else {
            self.completion = None;
            return;
        };

        let prefix = &self.input()[token_start..prefix_end];
        let prefix = prefix.to_ascii_lowercase();
        let mut candidates = self
            .command_candidates()
            .into_iter()
            .filter(|candidate| candidate.command.to_ascii_lowercase().starts_with(&prefix))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|candidate| !candidate.command.eq_ignore_ascii_case(&prefix));
        if candidates.is_empty() {
            self.completion = None;
            return;
        }

        let selected_command = self.completion.as_ref().and_then(|completion| {
            completion
                .candidates
                .get(completion.selected_item)
                .map(|candidate| candidate.command.as_str())
        });
        let selected_item = candidates
            .iter()
            .position(|candidate| candidate.command.eq_ignore_ascii_case(&prefix))
            .or_else(|| {
                selected_command.and_then(|command| {
                    candidates
                        .iter()
                        .position(|candidate| candidate.command == command)
                })
            })
            .unwrap_or(0)
            .min(candidates.len().saturating_sub(1));
        self.completion = Some(CompletionState {
            candidates,
            selected_item,
            token_start,
            token_end,
        });
    }

    fn command_candidates(&self) -> Vec<CompletionCandidate> {
        let mut candidates = BUILTIN_COMMANDS
            .iter()
            .map(|(command, description)| CompletionCandidate {
                command: (*command).to_string(),
                description: (*description).to_string(),
            })
            .collect::<Vec<_>>();
        for skill in self.skill_catalog.user_invocable() {
            let command = format!("/{}", skill.name);
            if candidates
                .iter()
                .all(|candidate| candidate.command != command)
            {
                candidates.push(CompletionCandidate {
                    command,
                    description: skill.description.clone(),
                });
            }
        }
        candidates
    }

    fn move_completion(&mut self, delta: isize) {
        let Some(completion) = self.completion.as_mut() else {
            return;
        };
        completion.selected_item = (completion.selected_item as isize + delta)
            .rem_euclid(completion.candidates.len() as isize)
            as usize;
    }

    fn dismiss_completion(&mut self) {
        self.completion = None;
    }

    fn accept_completion(&mut self) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let Some(candidate) = completion.candidates.get(completion.selected_item) else {
            return;
        };
        self.input.replace_range(
            completion.token_start,
            completion.token_end,
            &candidate.command,
        );
    }
}

fn slash_command_context(text: &str, cursor: usize) -> Option<(usize, usize, usize)> {
    if !text.starts_with('/') || cursor < 1 || cursor > text.len() {
        return None;
    }
    let token_end = text
        .find(|character: char| character.is_whitespace())
        .unwrap_or(text.len());
    if cursor > token_end {
        return None;
    }
    Some((0, token_end, cursor))
}

fn invoked_skill<'a>(catalog: &'a SkillCatalog, prompt: &str) -> Option<&'a Skill> {
    let token_end = prompt
        .find(|character: char| character.is_whitespace())
        .unwrap_or(prompt.len());
    let token = prompt.get(..token_end)?;
    let name = token.strip_prefix('/')?;
    if name.is_empty() {
        return None;
    }
    catalog.find(name).filter(|skill| skill.user_invocable)
}

fn skill_selection_for_invocation(
    catalog: &SkillCatalog,
    active: &SkillSelection,
    prompt: &str,
) -> Option<SkillSelection> {
    let skill = invoked_skill(catalog, prompt)?;
    if active.contains(&skill.name) {
        return None;
    }
    let mut selection = active.clone();
    selection.toggle(catalog, &skill.name);
    Some(selection)
}

pub fn handle_key(app: &mut App, key: KeyEvent) -> UiAction {
    if key.kind != KeyEventKind::Press {
        return UiAction::None;
    }

    if app.picker.is_some() {
        return handle_picker_key(app, key);
    }
    if app.show_context && key.code == KeyCode::Esc {
        app.show_context = false;
        return UiAction::None;
    }
    if app.show_context && matches!(key.code, KeyCode::PageDown | KeyCode::PageUp) {
        let limit = app.context_scroll_limit.get();
        app.context_scroll = if key.code == KeyCode::PageDown {
            app.context_scroll.saturating_add(5).min(limit)
        } else {
            app.context_scroll.min(limit).saturating_sub(5)
        };
        return UiAction::None;
    }
    if key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL {
        app.transcript_expanded = !app.transcript_expanded;
        app.queue_all_screen_changes();
        return UiAction::None;
    }
    if key.code == KeyCode::Esc && app.transcript_expanded {
        app.transcript_expanded = false;
        app.queue_all_screen_changes();
        return UiAction::None;
    }

    if key.code == KeyCode::Char('k') && key.modifiers == KeyModifiers::CONTROL {
        if !app.blocked {
            return UiAction::LoadTools;
        }
        return UiAction::None;
    }

    if key.code == KeyCode::Char('s')
        && key.modifiers == KeyModifiers::CONTROL
        && app.picker.is_none()
    {
        if !app.blocked {
            return UiAction::LoadSkills;
        }
        return UiAction::None;
    }

    if app.reconnecting {
        return UiAction::None;
    }

    if app.blocked {
        return match key.code {
            KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => UiAction::Quit,
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => UiAction::Quit,
            _ => UiAction::None,
        };
    }

    if app.completion.is_some() {
        match key.code {
            KeyCode::Esc => {
                app.dismiss_completion();
                return UiAction::None;
            }
            KeyCode::Up => {
                app.move_completion(-1);
                return UiAction::None;
            }
            KeyCode::Down => {
                app.move_completion(1);
                return UiAction::None;
            }
            KeyCode::Tab => {
                app.accept_completion();
                return UiAction::None;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc if app.status.busy => UiAction::Interrupt,
        KeyCode::BackTab => UiAction::SetPlanMode(!app.plan_mode),
        KeyCode::Char('x') if key.modifiers == KeyModifiers::CONTROL => UiAction::Quit,
        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => UiAction::Quit,
        KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL && !app.status.busy => {
            UiAction::NewConversation
        }
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => UiAction::LoadModels,
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            app.context_expanded = false;
            UiAction::LoadUsage
        }
        KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL && app.fleet_active => {
            if app.show_todos {
                app.show_todos = false;
                app.todo_refresh_requested = false;
                UiAction::None
            } else {
                UiAction::LoadTodos
            }
        }
        KeyCode::Char('i') if key.modifiers == KeyModifiers::CONTROL => {
            app.show_internals = !app.show_internals;
            app.queue_all_screen_changes();
            UiAction::None
        }
        KeyCode::Up => {
            app.move_input_up();
            UiAction::None
        }
        KeyCode::Down => {
            app.move_input_down();
            UiAction::None
        }
        KeyCode::Left => {
            app.move_input_left();
            UiAction::None
        }
        KeyCode::Right => {
            app.move_input_right();
            UiAction::None
        }
        KeyCode::Home => {
            app.move_input_home(false);
            UiAction::None
        }
        KeyCode::End => {
            app.move_input_end(false);
            UiAction::None
        }
        KeyCode::Delete => {
            app.delete_input();
            UiAction::None
        }
        KeyCode::Enter if is_multiline_enter(key, shift_is_pressed()) => {
            app.insert_newline();
            UiAction::None
        }
        KeyCode::Enter => {
            let input = app.take_input();
            if input.trim().is_empty() {
                UiAction::None
            } else if let Some(command) = input.trim().strip_prefix('!') {
                app.dismiss_startup_surface();
                UiAction::Shell(command.trim().to_string())
            } else if matches!(input.trim(), "/exit" | "/quit") {
                UiAction::Quit
            } else if input.trim() == "/clear" {
                if app.status.busy {
                    UiAction::LocalCommandError(
                        "/clear is available once the turn finishes.".to_string(),
                    )
                } else {
                    UiAction::NewConversation
                }
            } else if input.trim() == "/model" {
                app.dismiss_startup_surface();
                UiAction::LoadModels
            } else if input.trim() == "/compact" || input.trim().starts_with("/compact ") {
                app.dismiss_startup_surface();
                UiAction::Compact(input.trim()["/compact".len()..].trim().to_string())
            } else if input.trim() == "/login" {
                app.dismiss_startup_surface();
                let program = crate::config::copilot_program();
                app.external_command = Some(vec![program, "login".into()]);
                UiAction::None
            } else if input.trim() == "/logout" {
                app.dismiss_startup_surface();
                UiAction::Logout
            } else if input.trim() == "/plan" {
                UiAction::SetPlanMode(!app.plan_mode)
            } else if input.trim() == "/copy" {
                UiAction::CopyLast
            } else if input.trim() == "/diff" {
                app.dismiss_startup_surface();
                UiAction::ShowDiff
            } else if let Some(directory) = input.trim().strip_prefix("/add-dir") {
                app.dismiss_startup_surface();
                UiAction::AddDir(directory.trim().to_string())
            } else if input.trim() == "/permissions" {
                app.dismiss_startup_surface();
                UiAction::ShowPermissions
            } else if input.trim() == "/hooks" {
                app.dismiss_startup_surface();
                UiAction::ShowHooks
            } else if input.trim() == "/effort" {
                app.dismiss_startup_surface();
                UiAction::LoadModels
            } else if input.trim() == "/export" || input.trim().starts_with("/export ") {
                app.dismiss_startup_surface();
                UiAction::Export(input.trim()["/export".len()..].trim().to_string())
            } else if input.trim() == "/mcp" {
                app.dismiss_startup_surface();
                UiAction::ListMcp
            } else if let Some(rest) = input.trim().strip_prefix("/mcp ") {
                app.dismiss_startup_surface();
                match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                    ["enable", name] => UiAction::SetMcpServer(name.to_string(), true),
                    ["disable", name] => UiAction::SetMcpServer(name.to_string(), false),
                    _ => UiAction::LocalCommandError(
                        "Usage: /mcp, /mcp enable NAME, /mcp disable NAME".to_string(),
                    ),
                }
            } else if input.trim() == "/init" {
                app.dismiss_startup_surface();
                UiAction::Send(INIT_PROMPT.to_string())
            } else if input.trim() == "/help" {
                app.dismiss_startup_surface();
                app.add_local_command("/help");
                UiAction::LocalCommandError(help_text())
            } else if input == "/status" {
                app.dismiss_startup_surface();
                UiAction::LoadStatus
            } else if input == "/context" || input == "/context all" {
                app.dismiss_startup_surface();
                app.context_expanded = input == "/context all";
                app.show_context = true;
                app.context_scroll = 0;
                UiAction::LoadUsageCommand
            } else if input.split_whitespace().next() == Some("/usage") {
                UiAction::LocalCommandError("Unknown command: /usage".to_string())
            } else if input.split_whitespace().next() == Some("/context") {
                UiAction::LocalCommandError("Use /context or /context all.".to_string())
            } else if input == "/agent" {
                app.dismiss_startup_surface();
                UiAction::LoadAgents
            } else if input == "/resume" {
                app.dismiss_startup_surface();
                UiAction::LoadSessions
            } else if matches!(
                input.split_whitespace().next(),
                Some("/status" | "/resume" | "/agent")
            ) {
                let command = input.split_whitespace().next().unwrap_or_default();
                UiAction::LocalCommandError(format!(
                    "{command} does not accept arguments. Use {command} without arguments."
                ))
            } else if let Some(prompt) = input.strip_prefix("/fleet ") {
                let prompt = prompt.trim();
                if prompt.is_empty() {
                    UiAction::None
                } else {
                    app.dismiss_startup_surface();
                    UiAction::StartFleet(prompt.to_string())
                }
            } else {
                app.dismiss_startup_surface();
                UiAction::Send(input)
            }
        }
        KeyCode::Backspace => {
            app.pop_input();
            UiAction::None
        }
        KeyCode::Char(_)
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            UiAction::None
        }
        KeyCode::Char(character) => {
            if character == '/' && app.input().is_empty() {
                app.dismiss_startup_surface();
            }
            app.push_input(character);
            UiAction::None
        }
        _ => UiAction::None,
    }
}

const INIT_PROMPT: &str =
    "Analyze this codebase and write a concise CLAUDE.md at the project root \
(update it if it exists) for future agents: build/test/lint commands, the high-level architecture \
that needs several files to understand, and non-obvious conventions. No generic advice.";

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                TABLE[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

fn help_text() -> String {
    let mut text = String::from("Commands:\n");
    for (command, description) in BUILTIN_COMMANDS {
        text.push_str(&format!("  {command:<10} {description}\n"));
    }
    text.push_str(
        "Shortcuts:\n  !cmd run shell · Shift+Tab plan mode · Esc interrupt · Shift+Enter newline\n  \
         Ctrl+O details · Ctrl+P model · Ctrl+K tools · Ctrl+S skills · Ctrl+U context\n  \
         Ctrl+N new · Ctrl+C exit",
    );
    text
}

fn handle_picker_key(app: &mut App, key: KeyEvent) -> UiAction {
    let picker = app.picker;
    if matches!(picker, Some(PickerKind::Approval)) {
        match key.code {
            KeyCode::Char('y') => return UiAction::Approval(ApprovalDecision::ApproveOnce),
            KeyCode::Char('n') if key.modifiers == KeyModifiers::NONE => {
                return UiAction::Approval(ApprovalDecision::Deny)
            }
            KeyCode::Char('a')
                if app
                    .pending_approval()
                    .is_some_and(|request| request.category.supports_trust()) =>
            {
                return UiAction::Approval(ApprovalDecision::Trust);
            }
            KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => return UiAction::None,
            _ => {}
        }
        if key.code == KeyCode::Esc {
            return UiAction::Approval(ApprovalDecision::Deny);
        }
    }
    match key.code {
        KeyCode::Esc => {
            app.cancel_picker();
            UiAction::None
        }
        KeyCode::Up => {
            app.move_selection(-1);
            UiAction::None
        }
        KeyCode::Char('k') | KeyCode::Char('j') if key.modifiers == KeyModifiers::NONE => {
            app.move_selection(if matches!(key.code, KeyCode::Char('k')) {
                -1
            } else {
                1
            });
            UiAction::None
        }
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            app.move_selection(-1);
            UiAction::None
        }
        KeyCode::Down => {
            app.move_selection(1);
            UiAction::None
        }
        KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
            app.move_selection(1);
            UiAction::None
        }
        KeyCode::PageUp => {
            app.move_selection(-(MAX_PICKER_ROWS as isize));
            UiAction::None
        }
        KeyCode::PageDown => {
            app.move_selection(MAX_PICKER_ROWS as isize);
            UiAction::None
        }
        KeyCode::Left if matches!(picker, Some(PickerKind::Models)) => {
            app.cycle_picker_option(true);
            UiAction::None
        }
        KeyCode::Right if matches!(picker, Some(PickerKind::Models)) => {
            app.cycle_picker_option(false);
            UiAction::None
        }
        KeyCode::Char(' ') if matches!(picker, Some(PickerKind::Tools)) => {
            app.toggle_selected_tool();
            UiAction::None
        }
        KeyCode::Char(' ') if matches!(picker, Some(PickerKind::Skills)) => {
            app.toggle_selected_skill();
            UiAction::None
        }
        KeyCode::Char('s') if matches!(picker, Some(PickerKind::Tools)) => {
            app.choose_shell_only();
            UiAction::None
        }
        KeyCode::Char('a') if matches!(picker, Some(PickerKind::Tools)) => {
            app.choose_all_tools();
            UiAction::None
        }
        KeyCode::Char('n')
            if matches!(picker, Some(PickerKind::Skills))
                && key.modifiers == KeyModifiers::NONE =>
        {
            app.choose_no_skills();
            UiAction::None
        }
        KeyCode::Char('a')
            if matches!(picker, Some(PickerKind::Skills))
                && key.modifiers == KeyModifiers::NONE =>
        {
            app.choose_all_skills();
            UiAction::None
        }
        KeyCode::Char(character) if ('1'..='9').contains(&character) => {
            let index = character as usize - '1' as usize;
            if index >= picker_item_count(app) {
                return UiAction::None;
            }
            app.selected_item = index;
            app.adjust_picker_window(index, MAX_PICKER_ROWS);
            match picker {
                Some(PickerKind::Tools) | Some(PickerKind::Skills) => {
                    if matches!(picker, Some(PickerKind::Tools)) {
                        app.toggle_selected_tool();
                    } else {
                        app.toggle_selected_skill();
                    }
                    UiAction::None
                }
                Some(PickerKind::Approval) => app.choose_selected(),
                Some(PickerKind::Sessions)
                | Some(PickerKind::Models)
                | Some(PickerKind::Agents) => app.choose_selected(),
                None => UiAction::None,
            }
        }
        KeyCode::Enter => app.choose_selected(),
        _ => UiAction::None,
    }
}

fn is_multiline_enter(key: KeyEvent, shift_pressed: bool) -> bool {
    key.code == KeyCode::Enter && (key.modifiers.contains(KeyModifiers::SHIFT) || shift_pressed)
}

#[cfg(windows)]
fn shift_is_pressed() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};

    unsafe { GetAsyncKeyState(VK_SHIFT as i32) < 0 }
}

#[cfg(not(windows))]
fn shift_is_pressed() -> bool {
    false
}

pub fn draw(frame: &mut Frame, app: &App) {
    draw_frame(frame, app, None, Platform::current(), 0);
}

pub fn cleanup_after_quit<B: Backend>(terminal: &mut Terminal<B>) -> io::Result<()> {
    terminal.clear()
}

pub fn draw_with_screen(
    frame: &mut Frame,
    app: &App,
    screen: &mut ScreenModel,
    animation_elapsed_ms: u64,
) {
    draw_with_screen_for_platform(
        frame,
        app,
        screen,
        Platform::current(),
        animation_elapsed_ms,
    );
}

#[doc(hidden)]
pub fn draw_with_screen_for_platform(
    frame: &mut Frame,
    app: &App,
    screen: &mut ScreenModel,
    platform: Platform,
    animation_elapsed_ms: u64,
) {
    draw_frame(frame, app, Some(screen), platform, animation_elapsed_ms);
}

fn draw_frame(
    frame: &mut Frame,
    app: &App,
    screen: Option<&mut ScreenModel>,
    platform: Platform,
    animation_elapsed_ms: u64,
) {
    let prompt_layout = prompt_layout(app, frame.area());
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(prompt_layout.total_height),
        ])
        .split(frame.area());

    let startup_lines =
        startup_surface_lines(app, layout[0].width as usize, layout[0].height as usize);
    let startup_height = startup_lines.len().min(layout[0].height as usize) as u16;
    let startup_area = Rect::new(layout[0].x, layout[0].y, layout[0].width, startup_height);
    let chat_area = if startup_height > 0 {
        Rect::default()
    } else {
        layout[0]
    };
    let prompt_area = if startup_height > 0 {
        Rect::new(
            frame.area().x,
            frame.area().y.saturating_add(startup_height),
            frame.area().width,
            prompt_layout.total_height,
        )
    } else {
        layout[1]
    };
    if startup_height > 0 {
        frame.render_widget(Paragraph::new(startup_lines), startup_area);
    }
    if app.show_context {
        let lines = context_detail_lines(app, chat_area.width as usize);
        let limit = lines
            .len()
            .saturating_sub(chat_area.height as usize)
            .min(u16::MAX as usize) as u16;
        app.context_scroll_limit.set(limit);
        let scroll = app.context_scroll.min(limit);
        frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), chat_area);
    } else if let Some(screen) = screen {
        draw_live_chat(
            frame,
            app,
            screen,
            chat_area,
            platform,
            animation_elapsed_ms,
        );
    } else {
        draw_chat(frame, app, chat_area, animation_elapsed_ms);
    }
    draw_prompt(frame, app, prompt_area, prompt_layout);
}

pub async fn run(runtime: AppRuntime, model: Option<String>) -> io::Result<()> {
    run_with_settings(runtime, model, false).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalCapabilities {
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
}

impl TerminalCapabilities {
    fn current() -> Self {
        Self {
            stdin_is_terminal: io::stdin().is_terminal(),
            stdout_is_terminal: io::stdout().is_terminal(),
        }
    }

    fn is_interactive(self) -> bool {
        self.stdin_is_terminal && self.stdout_is_terminal
    }
}

trait TerminalStartupOperationAdapter {
    fn initialize(&mut self) -> io::Result<()>;
    fn reset_visible_viewport(&mut self) -> io::Result<()>;
    fn first_draw(&mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + '_>>;
    fn restore(&mut self) -> io::Result<()>;
}

async fn run_terminal_startup<T: TerminalStartupOperationAdapter + ?Sized>(
    startup: &mut T,
    capabilities: TerminalCapabilities,
) -> io::Result<()> {
    if !capabilities.is_interactive() {
        return Ok(());
    }

    startup.initialize()?;
    let _ = startup.reset_visible_viewport();
    let result = startup.first_draw().await;
    let restore_result = startup.restore();
    result.and(restore_result)
}

fn clear_visible_viewport<W: io::Write>(writer: &mut W) -> io::Result<()> {
    crossterm::execute!(
        writer,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0),
        crossterm::style::Print("\n"),
    )
}

struct InteractiveTerminalStartup {
    actions: Vec<UiAction>,
    terminal: Option<Terminal<CrosstermBackend<io::Stdout>>>,
    runtime: Option<AppRuntime>,
    model: Option<String>,
    reduced_motion: bool,
}

impl InteractiveTerminalStartup {
    fn new(runtime: AppRuntime, model: Option<String>, reduced_motion: bool) -> Self {
        Self {
            actions: Vec::new(),
            terminal: None,
            runtime: Some(runtime),
            model,
            reduced_motion,
        }
    }
}

impl TerminalStartupOperationAdapter for InteractiveTerminalStartup {
    fn initialize(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(error) = enter_main_screen(&mut stdout) {
            let _ = disable_raw_mode();
            let _ = restore_main_screen(&mut stdout);
            return Err(error);
        }

        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::with_options(backend, terminal_options()) {
            Ok(terminal) => terminal,
            Err(error) => {
                let _ = disable_raw_mode();
                let _ = restore_main_screen(&mut io::stdout());
                return Err(error);
            }
        };
        if let Err(error) = terminal.hide_cursor() {
            let _ = restore_terminal(&mut terminal);
            return Err(error);
        }

        self.terminal = Some(terminal);
        Ok(())
    }

    fn reset_visible_viewport(&mut self) -> io::Result<()> {
        let terminal = self
            .terminal
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal is not initialized"))?;
        clear_visible_viewport(terminal.backend_mut())
    }

    fn first_draw(&mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + '_>> {
        let runtime = match self.runtime.take() {
            Some(runtime) => runtime,
            None => return Box::pin(async { Err(io::Error::other("runtime is not initialized")) }),
        };
        let terminal = match self.terminal.as_mut() {
            Some(terminal) => terminal,
            None => {
                return Box::pin(async { Err(io::Error::other("terminal is not initialized")) })
            }
        };
        let model = self.model.take();
        let actions = std::mem::take(&mut self.actions);
        Box::pin(run_loop(
            terminal,
            runtime,
            model,
            self.reduced_motion,
            actions,
        ))
    }

    fn restore(&mut self) -> io::Result<()> {
        match self.terminal.as_mut() {
            Some(terminal) => restore_terminal(terminal),
            None => Ok(()),
        }
    }
}

pub async fn run_with_settings(
    runtime: AppRuntime,
    model: Option<String>,
    reduced_motion: bool,
) -> io::Result<()> {
    let mut startup = InteractiveTerminalStartup::new(runtime, model, reduced_motion);
    run_terminal_startup(&mut startup, TerminalCapabilities::current()).await
}

/// Starts the interactive session and runs `actions` (resume, initial prompt) first.
pub async fn run_with_startup(
    runtime: AppRuntime,
    reduced_motion: bool,
    actions: Vec<UiAction>,
) -> io::Result<()> {
    let mut startup = InteractiveTerminalStartup::new(runtime, None, reduced_motion);
    startup.actions = actions;
    run_terminal_startup(&mut startup, TerminalCapabilities::current()).await
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut runtime: AppRuntime,
    model: Option<String>,
    reduced_motion: bool,
    startup_actions: Vec<UiAction>,
) -> io::Result<()> {
    let reasoning_effort = displayed_reasoning_effort(
        &runtime.models,
        model.as_deref(),
        runtime.active_model_options.reasoning_effort.as_deref(),
    );
    let local_model_ids = runtime
        .provider_registry
        .as_ref()
        .map(|registry| registry.qualified_model_ids())
        .unwrap_or_default();
    let mut app = App::new_with_working_directory(model, &runtime.working_directory);
    app.set_reduced_motion(reduced_motion);
    app.preload_models(runtime.models.clone());
    app.set_local_model_ids(local_model_ids);
    app.set_toolset(runtime.active_toolset);
    app.set_skill_catalog(runtime.skill_catalog.clone());
    app.set_skill_selection(runtime.active_skill_selection.clone());
    app.set_session_id(runtime.session.id().to_string());
    for diagnostic in runtime.skill_catalog.diagnostics() {
        app.add_diagnostic(format!(
            "skill discovery: {} ({})",
            diagnostic.message,
            diagnostic.path.display()
        ));
    }
    for banner in std::mem::take(&mut runtime.startup_banners) {
        app.apply(banner);
    }
    app.set_reasoning_effort(reasoning_effort);
    let mut events = runtime.session.subscribe();
    let mut screen_model = ScreenModel::default();
    let mut permission_requests_open = true;
    let mut usage_refresh = tokio::time::interval(Duration::from_secs(2));
    usage_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut terminal_events = EventStream::new();
    let mut state_changed = true;
    // Claude's idle `Notification`: fired once, 60s after a turn ends without new input.
    let mut was_busy = false;
    let mut check_auto_compact = false;
    let mut idle_since: Option<std::time::Instant> = None;
    if !startup_actions.is_empty() {
        app.dismiss_startup_surface();
        app.startup_actions.extend(startup_actions);
        process_terminal_events(&mut app, Some(&mut runtime), Some(&mut events), None).await?;
    }

    while !app.should_quit() {
        if let Some(command) = app.external_command.take() {
            // Hand the terminal to the program (e.g. `copilot login`'s device flow), then resume.
            drop(terminal_events);
            restore_terminal(terminal)?;
            println!();
            let status = tokio::task::block_in_place(|| {
                std::process::Command::new(&command[0])
                    .args(&command[1..])
                    .status()
            });
            enable_raw_mode()?;
            enter_main_screen(&mut io::stdout())?;
            terminal.hide_cursor()?;
            terminal.clear()?;
            terminal_events = EventStream::new();
            app.add_local_command(&format!("/{}", command[1..].join(" ")));
            app.add_local_output(match status {
                Ok(status) if status.success() => format!("{} finished.", command.join(" ")),
                Ok(status) => format!("{} exited with {status}.", command.join(" ")),
                Err(error) => format!("could not run {}: {error}", command[0]),
            });
            app.queue_all_screen_changes();
        }
        screen_model.set_verbose(app.transcript_expanded());
        for change in app.take_screen_changes() {
            screen_model.apply_change(terminal, change)?;
        }
        let schedule = RunLoopSchedule::for_app(&app, state_changed);
        if schedule.redraw {
            let animation_elapsed_ms = app.animation_elapsed_ms();
            app.advance_spinner(animation_elapsed_ms);
            terminal.draw(|frame| {
                draw_with_screen(frame, &app, &mut screen_model, animation_elapsed_ms)
            })?;
        }
        state_changed = false;

        tokio::select! {
            result = events.recv() => {
                match result {
                Ok(event) => {
                    crate::claude_hooks::on_session_event(
                        &runtime.claude_hooks,
                        runtime.session.id().as_ref(),
                        &event,
                    );
                    if event.event_type == "session.mode_changed" {
                        if let Some(data) = event.typed_data::<copilot_sdk::session_events::SessionModeChangedData>() {
                            app.plan_mode = data.new_mode == copilot_sdk::session_events::SessionMode::Plan;
                        }
                    }
                    if let Some(update) = crate::events::event_update(&event) {
                        if let EventUpdate::ModelChanged { model } = &update {
                            app.set_reasoning_effort(displayed_reasoning_effort(
                                &runtime.models,
                                Some(model),
                                runtime.active_model_options.reasoning_effort.as_deref(),
                            ));
                        }
                        app.apply(update);
                    }
                }
                Err(error) => match error.kind() {
                    RecvErrorKind::Lagged(lagged) => app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::Warning,
                        message: format!("event stream lagged by {} events", lagged.skipped()),
                        url: None,
                    }),
                    RecvErrorKind::Closed => {
                        recover_connection(&mut app, &mut runtime, &mut events).await?;
                    }
                    _ => app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::Warning,
                        message: format!("event stream error: {error}"),
                        url: None,
                    }),
                }
                }
                state_changed = true;
            },
            request = runtime.permission_requests.recv(), if permission_requests_open => match request {
                Some(request) => {
                    runtime.notify(
                        "permission_prompt",
                        format!(
                            "Picopilot needs your permission to use {}",
                            match request.category {
                                crate::permissions::ApprovalCategory::Shell => "Bash",
                                crate::permissions::ApprovalCategory::Task => "Task",
                                crate::permissions::ApprovalCategory::ExternalWrite => "Write",
                                crate::permissions::ApprovalCategory::Edit => "Edit",
                                _ => request.tool_name.as_str(),
                            }
                        ),
                    );
                    app.enqueue_approval(request);
                    state_changed = true;
                }
                None => permission_requests_open = false,
            },
            _ = usage_refresh.tick() => {
                if app.status.busy {
                    idle_since = None;
                    was_busy = true;
                } else if std::mem::take(&mut was_busy) {
                    idle_since = Some(std::time::Instant::now());
                    check_auto_compact = true;
                }
                if idle_since.is_some_and(|since| since.elapsed() >= Duration::from_secs(60)) {
                    idle_since = None;
                    runtime.notify("idle_prompt", "Picopilot is waiting for your input".to_string());
                }
                refresh_status_cost(&mut app, &mut runtime, &mut events).await?;
                if std::mem::take(&mut check_auto_compact) {
                    auto_compact(&mut app, &runtime).await;
                }
                state_changed = true;
            },
            terminal_event = terminal_events.next() => match terminal_event {
                Some(Ok(terminal_event)) => {
                    state_changed |= process_terminal_events(
                        &mut app,
                        Some(&mut runtime),
                        Some(&mut events),
                        Some(terminal_event),
                    ).await?;
                }
                Some(Err(error)) => return Err(error),
                None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "terminal event stream closed")),
            },
            _ = schedule.wait_for_animation_tick() => { state_changed = true; },
        }
        if state_changed {
            refresh_todos_if_requested(&mut app, &mut runtime, &mut events).await?;
        }
    }

    finish_run_loop(terminal)
}

/// Claude-style auto-compaction between turns: `PreCompact` (`auto`) runs before compacting.
async fn auto_compact(app: &mut App, runtime: &AppRuntime) {
    let Some(usage) = app.status.usage.as_ref() else {
        return;
    };
    if usage.token_limit <= 0
        || usage.current_tokens
            < crate::claude_hooks::compaction_point(usage.token_limit, runtime.compact_at)
    {
        return;
    }
    if let Some(hooks) = runtime.claude_hooks.clone() {
        hooks
            .pre_compact(runtime.session.id().as_ref(), "auto", "")
            .await;
    }
    // Picopilot already ran `PreCompact`; `manual` keeps the runtime event from re-firing it.
    let request = copilot_sdk::rpc::HistoryCompactRequest {
        trigger: Some(copilot_sdk::rpc::HistoryCompactRequestTrigger::Manual),
        ..Default::default()
    };
    match runtime
        .session
        .rpc()
        .history()
        .compact_with_params(request)
        .await
    {
        Ok(_) => app.add_local_output("Conversation compacted automatically."),
        Err(error) => app.add_local_output(format!("could not auto-compact: {error}")),
    }
}

fn finish_run_loop<B: Backend>(terminal: &mut Terminal<B>) -> io::Result<()> {
    cleanup_after_quit(terminal)
}

async fn refresh_status_cost(
    app: &mut App,
    runtime: &mut AppRuntime,
    events: &mut EventSubscription,
) -> io::Result<()> {
    match runtime.session.rpc().usage().get_metrics().await {
        Ok(metrics) => app.set_usage_metrics(usage_metrics_snapshot(&metrics)),
        Err(error) if error.is_transport_failure() => {
            app.apply(EventUpdate::UsageMetricsRefreshFailed);
            recover_connection(app, runtime, events).await?;
        }
        Err(_) => app.apply(EventUpdate::UsageMetricsRefreshFailed),
    }
    match runtime
        .session
        .rpc()
        .metadata()
        .get_context_attribution()
        .await
    {
        Ok(result) => app.set_context_attribution(context_attribution_snapshot(&result)),
        Err(error) if error.is_transport_failure() => {
            app.apply(EventUpdate::ContextRefreshFailed);
            recover_connection(app, runtime, events).await?;
        }
        Err(_) => app.apply(EventUpdate::ContextRefreshFailed),
    }
    Ok(())
}

fn consume_terminal_event(app: &mut App, event: Event) -> Option<UiAction> {
    match event {
        Event::Resize(_, _) => Some(UiAction::None),
        Event::Paste(pasted)
            if app.picker.is_none()
                && app.pending_approval().is_none()
                && !app.blocked
                && !app.reconnecting =>
        {
            app.insert_paste(&pasted);
            Some(UiAction::None)
        }
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(handle_key(app, key)),
        _ => None,
    }
}
async fn process_terminal_events(
    app: &mut App,
    mut runtime: Option<&mut AppRuntime>,
    mut events: Option<&mut EventSubscription>,
    first_event: Option<Event>,
) -> io::Result<bool> {
    // Draining any burst of already-buffered raw terminal events beyond
    // `first_event` only makes sense against a real terminal's ambient input
    // source (the live `run_loop`, which always passes a runtime). The
    // test-only harness (`run_loop_for_test`, `runtime: None`) injects a
    // single synthetic event and must not fall through to the global
    // `crossterm::event::poll`/`read`, which has no input source to read
    // from outside a real terminal session.
    let drain_ambient_events = runtime.is_some();
    let mut first_event = first_event;
    let mut state_changed = false;
    loop {
        let action = match app.startup_actions.pop_front() {
            Some(action) => action,
            None => {
                let event = match first_event.take() {
                    Some(event) => event,
                    None if drain_ambient_events && event::poll(Duration::ZERO)? => event::read()?,
                    None => break,
                };
                let Some(action) = consume_terminal_event(app, event) else {
                    continue;
                };
                action
            }
        };
        state_changed = true;

        if action == UiAction::Quit {
            app.quit();
            continue;
        }
        let runtime = runtime
            .as_deref_mut()
            .ok_or_else(|| io::Error::other("runtime is required for this terminal action"))?;
        let events = events.as_deref_mut().ok_or_else(|| {
            io::Error::other("event subscription is required for this terminal action")
        })?;

        // Session futures are boxed: inline, debug builds add each one to this frame and Ctrl+N
        // overflowed the 1 MiB Windows main-thread stack.
        match action {
            UiAction::None => {}
            UiAction::Quit => unreachable!("quit actions are handled before runtime dispatch"),
            UiAction::Approval(decision) => {
                if let Some(request) = app.resolve_approval(decision) {
                    let _ = request.respond_to.send(decision);
                }
            }
            UiAction::LoadSessions => match runtime.client.list_sessions(None).await {
                Ok(sessions) => app.set_sessions(sessions),
                Err(error) if error.is_transport_failure() => {
                    Box::pin(recover_connection(app, runtime, events)).await?;
                }
                Err(error) => app.apply(crate::events::EventUpdate::Banner {
                    severity: crate::events::BannerSeverity::RecoverableError,
                    message: format!("could not list sessions: {error}"),
                    url: None,
                }),
            },
            UiAction::NewConversation => match Box::pin(runtime.new_conversation()).await {
                Ok(()) => {
                    *events = runtime.session.subscribe();
                    app.reset_for_new_conversation();
                    app.plan_mode = false;
                    app.set_session_id(runtime.session.id().to_string());
                    app.set_skill_selection(runtime.active_skill_selection.clone());
                    app.add_diagnostic("new conversation started");
                }
                Err(error) if error.is_transport_failure() => {
                    Box::pin(recover_connection(app, runtime, events)).await?;
                }
                Err(error) => app.apply(crate::events::EventUpdate::Banner {
                    severity: crate::events::BannerSeverity::RecoverableError,
                    message: format!("could not start new conversation: {error}"),
                    url: None,
                }),
            },
            UiAction::LoadModels => {
                app.set_models(runtime.models.clone());
            }
            UiAction::LoadAgents => match runtime.session.rpc().agent().list().await {
                Ok(list) => {
                    let active = runtime
                        .session
                        .rpc()
                        .agent()
                        .get_current()
                        .await
                        .ok()
                        .and_then(|result| result.agent)
                        .map(|agent| agent.id);
                    app.set_agents(list.agents, active);
                }
                Err(error) => app.add_local_output(format!("Could not list agents: {error}")),
            },
            UiAction::SelectAgent(agent) => {
                let result = if let Some(name) = agent.as_ref() {
                    runtime
                        .session
                        .rpc()
                        .agent()
                        .select(AgentSelectRequest { name: name.clone() })
                        .await
                        .map(|_| ())
                } else {
                    runtime.session.rpc().agent().deselect().await
                };
                match result {
                    Ok(()) => {
                        app.active_agent = agent.clone();
                        app.add_local_output(format!(
                            "Selected agent: {}",
                            agent.as_deref().unwrap_or("default")
                        ));
                    }
                    Err(error) => app.add_local_output(format!("Could not select agent: {error}")),
                }
            }
            UiAction::LoadTools => {
                app.open_tool_picker();
            }
            UiAction::LoadSkills => {
                app.open_skill_picker();
            }
            UiAction::LoadStatus => {
                app.add_local_command("/status");
                app.add_local_output_lines(status_detail_lines(app));
            }
            UiAction::LocalCommandError(message) => {
                app.add_local_output_lines(
                    message
                        .lines()
                        .map(|line| Line::from(sanitize_plain(line)))
                        .collect(),
                );
            }
            UiAction::Interrupt => match runtime.session.abort().await {
                Ok(()) => app.add_local_output("Interrupted by user"),
                Err(error) => app.add_local_output(format!("could not interrupt: {error}")),
            },
            UiAction::SetPlanMode(on) => match runtime.set_plan_mode(on).await {
                Ok(()) => app.plan_mode = on,
                Err(error) => app.add_local_output(format!("could not change mode: {error}")),
            },
            UiAction::PlanModeChanged(on) => app.plan_mode = on,
            UiAction::AddDir(directory) => {
                app.add_local_command(format!("/add-dir {directory}").trim_end());
                if directory.is_empty() {
                    app.add_local_output("Usage: /add-dir <path>");
                } else {
                    app.set_reconnecting(true);
                    let result =
                        Box::pin(runtime.add_directory(std::path::Path::new(&directory))).await;
                    app.set_reconnecting(false);
                    *events = runtime.session.subscribe();
                    app.set_session_id(runtime.session.id().to_string());
                    match result {
                        Ok(path) => app.add_local_output(format!(
                            "Added {} as a working directory",
                            path.display()
                        )),
                        Err(error) => {
                            app.add_local_output(format!("could not add directory: {error}"))
                        }
                    }
                }
            }
            UiAction::CopyLast => {
                app.add_local_command("/copy");
                match runtime.last_response().await {
                    Some(text) => {
                        // OSC 52 asks the terminal to set the system clipboard.
                        let _ = io::Write::write_all(
                            &mut io::stdout(),
                            format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).as_bytes(),
                        );
                        app.add_local_output("Copied the last response to the clipboard.");
                    }
                    None => app.add_local_output("No response to copy yet."),
                }
            }
            UiAction::ShowDiff => {
                app.add_local_command("/diff");
                let output = std::process::Command::new("git")
                    .args(["-c", "color.ui=never", "diff", "HEAD", "--stat"])
                    .current_dir(&runtime.working_directory)
                    .output();
                let text = match output {
                    Ok(output) if output.status.success() => {
                        let text = String::from_utf8_lossy(&output.stdout)
                            .trim_end()
                            .to_string();
                        if text.is_empty() {
                            "No uncommitted changes.".to_string()
                        } else {
                            text
                        }
                    }
                    Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
                    Err(error) => format!("could not run git: {error}"),
                };
                app.add_local_output_lines(
                    text.lines()
                        .map(|l| Line::from(sanitize_plain(l)))
                        .collect(),
                );
            }
            UiAction::Logout => {
                app.add_local_command("/logout");
                match runtime.logout().await {
                    Ok(message) => app.add_local_output(message),
                    Err(error) => app.add_local_output(format!("could not sign out: {error}")),
                }
            }
            UiAction::ShowPermissions => {
                app.add_local_command("/permissions");
                let lines = runtime.permission_summary();
                app.add_local_output_lines(
                    lines
                        .iter()
                        .map(|l| Line::from(sanitize_plain(l)))
                        .collect(),
                );
            }
            UiAction::ShowHooks => {
                app.add_local_command("/hooks");
                let lines = runtime
                    .claude_hooks
                    .as_ref()
                    .map(|hooks| hooks.describe())
                    .unwrap_or_else(
                        || vec!["No hooks configured in Claude settings files.".into()],
                    );
                app.add_local_output_lines(
                    lines
                        .iter()
                        .map(|l| Line::from(sanitize_plain(l)))
                        .collect(),
                );
            }
            UiAction::Export(file) => {
                app.add_local_command(format!("/export {file}").trim_end());
                let file = if file.is_empty() {
                    format!(
                        "conversation-{}.md",
                        &runtime.session.id().to_string()[..8.min(runtime.session.id().len())]
                    )
                } else {
                    file
                };
                match runtime.export(std::path::Path::new(&file)).await {
                    Ok(path) => {
                        app.add_local_output(format!("Conversation exported to {}", path.display()))
                    }
                    Err(error) => app.add_local_output(format!("could not export: {error}")),
                }
            }
            UiAction::ListMcp => {
                app.add_local_command("/mcp");
                let servers = runtime.mcp_servers();
                if servers.is_empty() {
                    app.add_local_output(
                        "No MCP servers configured (.mcp.json, ~/.claude.json, --mcp-config).",
                    );
                } else {
                    app.add_local_output_lines(
                        servers
                            .iter()
                            .map(|(name, server)| {
                                let kind = match server {
                                    copilot_sdk::types::McpServerConfig::Stdio(_) => "stdio",
                                    copilot_sdk::types::McpServerConfig::Http(_) => "http",
                                    copilot_sdk::types::McpServerConfig::Sse(_) => "sse",
                                    _ => "other",
                                };
                                let state = if runtime.mcp_server_enabled(name) {
                                    "on"
                                } else {
                                    "off"
                                };
                                Line::from(sanitize_plain(&format!("{name} · {kind} · {state}")))
                            })
                            .collect(),
                    );
                }
            }
            UiAction::SetMcpServer(name, enabled) => {
                let verb = if enabled { "enable" } else { "disable" };
                app.add_local_command(&format!("/mcp {verb} {name}"));
                app.set_reconnecting(true);
                let result = Box::pin(runtime.set_mcp_server(&name, enabled)).await;
                app.set_reconnecting(false);
                *events = runtime.session.subscribe();
                app.set_session_id(runtime.session.id().to_string());
                match result {
                    Ok(()) => app.add_local_output(format!("MCP server {name} {verb}d")),
                    Err(error) => app.add_local_output(format!("could not {verb} {name}: {error}")),
                }
            }
            UiAction::Shell(command) => {
                runtime.mark_conversation_started();
                let request = copilot_sdk::rpc::ShellExecuteUserRequestedRequest {
                    command,
                    request_id: copilot_sdk::types::RequestId::new(format!(
                        "picopilot-shell-{}",
                        app.entries.len()
                    )),
                };
                app.add_local_command(&format!("!{}", request.command));
                match runtime
                    .session
                    .rpc()
                    .shell()
                    .execute_user_requested(request)
                    .await
                {
                    Ok(result) => {
                        let text = result.error.unwrap_or(result.output);
                        let text = if text.trim().is_empty() {
                            "(No output)".to_string()
                        } else {
                            text
                        };
                        app.add_local_output_lines(
                            text.trim_end()
                                .lines()
                                .map(|line| Line::from(sanitize_plain(line)))
                                .collect(),
                        );
                    }
                    Err(error) => app.add_local_output(format!("could not run command: {error}")),
                }
            }
            UiAction::Compact(instructions) => {
                app.add_local_command(format!("/compact {instructions}").trim_end());
                if let Some(hooks) = runtime.claude_hooks.clone() {
                    hooks
                        .pre_compact(runtime.session.id().as_ref(), "manual", &instructions)
                        .await;
                }
                let request = copilot_sdk::rpc::HistoryCompactRequest {
                    custom_instructions: (!instructions.is_empty()).then_some(instructions),
                    trigger: Some(copilot_sdk::rpc::HistoryCompactRequestTrigger::Manual),
                    ..Default::default()
                };
                match runtime
                    .session
                    .rpc()
                    .history()
                    .compact_with_params(request)
                    .await
                {
                    Ok(_) => app.add_local_output("Conversation compacted."),
                    Err(error) => app.add_local_output(format!("could not compact: {error}")),
                }
            }
            UiAction::LoadUsage | UiAction::LoadUsageCommand => {
                Box::pin(refresh_status_cost(app, runtime, events)).await?;
                app.dismiss_startup_surface();
                app.show_context = true;
                app.context_scroll = 0;
            }
            UiAction::LoadTodos => {
                Box::pin(load_todos(app, runtime, events)).await?;
            }
            UiAction::Resume(session_id) => match Box::pin(runtime.resume(session_id)).await {
                Ok(history) => {
                    *events = runtime.session.subscribe();
                    app.plan_mode = false;
                    app.replace_history(&history);
                    app.set_session_id(runtime.session.id().to_string());
                    app.set_toolset(runtime.active_toolset);
                    app.set_skill_selection(runtime.active_skill_selection.clone());
                    app.set_model(runtime.active_model_options.model.clone());
                    if let Some(model) = runtime.active_model_options.model.clone() {
                        app.apply(crate::events::EventUpdate::ModelChanged {
                            model: model.clone(),
                        });
                        app.set_reasoning_effort(displayed_reasoning_effort(
                            &runtime.models,
                            Some(&model),
                            runtime.active_model_options.reasoning_effort.as_deref(),
                        ));
                    }
                    app.add_diagnostic("session resumed");
                }
                Err(error) if error.is_transport_failure() => {
                    Box::pin(recover_connection(app, runtime, events)).await?;
                }
                Err(error) => app.apply(crate::events::EventUpdate::Banner {
                    severity: crate::events::BannerSeverity::RecoverableError,
                    message: error.to_string(),
                    url: None,
                }),
            },
            UiAction::SwitchModel(selection) => {
                let model = selection.model.clone();
                let options = match selection.sdk_options() {
                    Ok(options) => options,
                    Err(error) => {
                        app.apply(crate::events::EventUpdate::Banner {
                            severity: crate::events::BannerSeverity::RecoverableError,
                            message: error,
                            url: None,
                        });
                        continue;
                    }
                };
                if let Err(error) = Box::pin(runtime.switch_model(
                    model.clone(),
                    options,
                    selection.reasoning_effort.clone(),
                    selection.context_tier.clone(),
                ))
                .await
                {
                    if error.is_transport_failure() {
                        Box::pin(recover_connection(app, runtime, events)).await?;
                    } else {
                        app.apply(crate::events::EventUpdate::Banner {
                            severity: crate::events::BannerSeverity::RecoverableError,
                            message: error.to_string(),
                            url: None,
                        });
                    }
                } else {
                    *events = runtime.session.subscribe();
                    // A context-tier change can keep the same model ID while changing
                    // the window. Never carry the old session's usage into the new one.
                    app.clear_context_usage();
                    app.set_session_id(runtime.session.id().to_string());
                    let displayed_reasoning = displayed_reasoning_effort(
                        &runtime.models,
                        Some(&model),
                        selection.reasoning_effort.as_deref(),
                    );
                    app.set_toolset(runtime.active_toolset);
                    let display_model = runtime
                        .models
                        .iter()
                        .find(|candidate| candidate.id == model)
                        .map(|candidate| sanitize_plain(&candidate.name))
                        .unwrap_or_else(|| sanitize_plain(&model));
                    let message = model_selection_message(
                        "Set model to",
                        &display_model,
                        displayed_reasoning.as_deref(),
                    );
                    app.set_reasoning_effort(displayed_reasoning);
                    app.apply(crate::events::EventUpdate::ModelChanged {
                        model: model.clone(),
                    });
                    app.add_local_output(message);
                }
            }
            UiAction::ApplyToolset(toolset) => {
                if app.toolset_change_is_blocked() {
                    app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::RecoverableError,
                        message: "tool selection can only change while the session is idle"
                            .to_string(),
                        url: None,
                    });
                    continue;
                }

                app.set_reconnecting(true);
                let result = Box::pin(runtime.set_toolset(toolset)).await;
                app.set_reconnecting(false);
                match result {
                    Ok(()) => {
                        *events = runtime.session.subscribe();
                        app.set_session_id(runtime.session.id().to_string());
                        app.set_toolset(runtime.active_toolset);
                        app.add_local_output(format!(
                            "Set tools to {}/{} enabled",
                            app.toolset.len(),
                            TOOL_COUNT
                        ));
                    }
                    Err(error) if error.is_transport_failure() => {
                        Box::pin(recover_connection(app, runtime, events)).await?;
                    }
                    Err(error) => app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::RecoverableError,
                        message: error.to_string(),
                        url: None,
                    }),
                }
            }
            UiAction::ApplySkills(selection) => {
                if app.skill_selection_change_is_blocked() {
                    app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::RecoverableError,
                        message: "skill selection can only change while the session is idle"
                            .to_string(),
                        url: None,
                    });
                    continue;
                }

                app.set_reconnecting(true);
                let result = Box::pin(runtime.set_skills(selection)).await;
                app.set_reconnecting(false);
                match result {
                    Ok(()) => {
                        *events = runtime.session.subscribe();
                        app.set_session_id(runtime.session.id().to_string());
                        app.set_skill_selection(runtime.active_skill_selection.clone());
                        app.add_local_output(format!(
                            "Set skills: {} enabled",
                            app.skill_selection.len()
                        ));
                    }
                    Err(error) if error.is_transport_failure() => {
                        Box::pin(recover_connection(app, runtime, events)).await?;
                    }
                    Err(error) => app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::RecoverableError,
                        message: error.to_string(),
                        url: None,
                    }),
                }
            }
            UiAction::Send(prompt) => {
                if let Some(selection) = skill_selection_for_invocation(
                    &runtime.skill_catalog,
                    &runtime.active_skill_selection,
                    &prompt,
                ) {
                    if app.skill_selection_change_is_blocked() {
                        app.apply(crate::events::EventUpdate::Banner {
                            severity: crate::events::BannerSeverity::RecoverableError,
                            message: "the requested skill can only be activated while the session is idle"
                                .to_string(),
                            url: None,
                        });
                        continue;
                    }
                    app.set_reconnecting(true);
                    let result = Box::pin(runtime.set_skills(selection)).await;
                    app.set_reconnecting(false);
                    match result {
                        Ok(()) => {
                            *events = runtime.session.subscribe();
                            app.set_session_id(runtime.session.id().to_string());
                            app.set_skill_selection(runtime.active_skill_selection.clone());
                        }
                        Err(error) if error.is_transport_failure() => {
                            Box::pin(recover_connection(app, runtime, events)).await?;
                            continue;
                        }
                        Err(error) => {
                            app.apply(crate::events::EventUpdate::Banner {
                                severity: crate::events::BannerSeverity::RecoverableError,
                                message: error.to_string(),
                                url: None,
                            });
                            continue;
                        }
                    }
                }
                app.add_user_message(prompt.clone());
                runtime.mark_conversation_started();
                let message = crate::runtime::prompt_message(prompt, &runtime.working_directory);
                match runtime.session.send(message).await {
                    Ok(_) => app.set_fleet_active(false),
                    Err(error) if error.is_transport_failure() => {
                        Box::pin(recover_connection(app, runtime, events)).await?;
                    }
                    Err(error) => app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::BlockingError,
                        message: format!("message could not be sent: {error}"),
                        url: None,
                    }),
                }
            }
            UiAction::StartFleet(prompt) => {
                app.add_user_message(format!("/fleet {prompt}"));
                runtime.mark_conversation_started();
                let session = &runtime.session;
                match send_with_fleet_fallback(
                    prompt,
                    |request| async move { session.rpc().fleet().start(request).await },
                    |prompt| async move {
                        session
                            .rpc()
                            .tasks()
                            .start_agent(TasksStartAgentRequest {
                                agent_type: "general-purpose".to_string(),
                                description: Some("Single-agent Fleet fallback".to_string()),
                                model: None,
                                name: "picopilot-task".to_string(),
                                prompt,
                            })
                            .await
                            .map(|_| ())
                    },
                    |error| error.is_transport_failure(),
                )
                .await
                {
                    Ok(SendPath::Fleet) => app.set_fleet_active(true),
                    Ok(SendPath::Single) => app.set_fleet_active(false),
                    Err(error) if error.is_transport_failure() => {
                        Box::pin(recover_connection(app, runtime, events)).await?;
                    }
                    Err(error) => app.apply(crate::events::EventUpdate::Banner {
                        severity: crate::events::BannerSeverity::BlockingError,
                        message: format!("message could not be sent: {error}"),
                        url: None,
                    }),
                }
            }
        }
    }
    Ok(state_changed)
}

#[cfg(test)]
async fn run_loop_for_test(
    terminal: &mut Terminal<ratatui::backend::TestBackend>,
    app: &mut App,
    first_event: Event,
) -> io::Result<()> {
    process_terminal_events(app, None, None, Some(first_event)).await?;
    if app.should_quit() {
        finish_run_loop(terminal)?;
    }
    Ok(())
}

async fn recover_connection(
    app: &mut App,
    runtime: &mut AppRuntime,
    events: &mut EventSubscription,
) -> io::Result<()> {
    let session_id = runtime.session.id().clone();
    app.mark_in_flight_tools_unknown();
    app.reject_pending_approvals();
    app.set_reconnecting(true);

    for attempt in 1..=MAX_RECOVERY_ATTEMPTS {
        app.apply(crate::events::EventUpdate::Banner {
            severity: crate::events::BannerSeverity::Warning,
            message: format!(
                "connection lost; reconnecting session '{session_id}' (attempt {attempt}/{MAX_RECOVERY_ATTEMPTS})"
            ),
            url: None,
        });

        match runtime.recover_transport().await {
            Ok(()) => {
                *events = runtime.session.subscribe();
                app.set_session_id(runtime.session.id().to_string());
                app.set_reconnecting(false);
                app.apply(crate::events::EventUpdate::Banner {
                    severity: crate::events::BannerSeverity::Warning,
                    message: "connection restored; in-flight tool outcomes remain unknown"
                        .to_string(),
                    url: None,
                });
                return Ok(());
            }
            Err(error) if is_fatal_recovery_error(&error) || attempt == MAX_RECOVERY_ATTEMPTS => {
                app.set_reconnecting(false);
                app.apply(crate::events::EventUpdate::Banner {
                    severity: crate::events::BannerSeverity::BlockingError,
                    message: format!(
                        "could not reconnect session '{session_id}' after {attempt} attempt(s): {error}"
                    ),
                    url: None,
                });
                app.quit();
                return Ok(());
            }
            Err(_) => tokio::time::sleep(recovery_backoff(attempt)).await,
        }
    }

    Ok(())
}

fn is_fatal_recovery_error(error: &RecoveryError) -> bool {
    matches!(
        error,
        RecoveryError::Resume(
            ResumeError::MissingSession { .. } | ResumeError::IdentityMismatch { .. }
        )
    )
}

async fn load_todos(
    app: &mut App,
    runtime: &mut AppRuntime,
    events: &mut EventSubscription,
) -> io::Result<()> {
    match runtime
        .session
        .rpc()
        .plan()
        .read_sql_todos_with_dependencies()
        .await
    {
        Ok(result) => app.set_todos(todo_snapshot(&result)),
        Err(error) if error.is_transport_failure() => {
            recover_connection(app, runtime, events).await?;
        }
        Err(error) => app.apply(crate::events::EventUpdate::Banner {
            severity: crate::events::BannerSeverity::RecoverableError,
            message: format!("could not load Fleet todos: {error}"),
            url: None,
        }),
    }
    Ok(())
}

async fn refresh_todos_if_requested(
    app: &mut App,
    runtime: &mut AppRuntime,
    events: &mut EventSubscription,
) -> io::Result<()> {
    if !app.take_todo_refresh_request() || !app.fleet_active || !app.todos_visible() {
        return Ok(());
    }
    load_todos(app, runtime, events).await
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    let raw_mode_result = disable_raw_mode();
    let terminal_result = restore_main_screen(terminal.backend_mut());
    let cursor_result = terminal.show_cursor();
    raw_mode_result?;
    terminal_result?;
    cursor_result
}

fn displayed_reasoning_effort(
    models: &[Model],
    model_id: Option<&str>,
    configured_effort: Option<&str>,
) -> Option<String> {
    configured_effort.map(str::to_owned).or_else(|| {
        let model_id = model_id?;
        models
            .iter()
            .find(|model| model.id == model_id)
            .and_then(|model| model.default_reasoning_effort.clone())
    })
}

fn model_selection_message(prefix: &str, model: &str, reasoning_effort: Option<&str>) -> String {
    format!(
        "{prefix} {model} (reasoning: {})",
        reasoning_effort.unwrap_or("model default")
    )
}

const INPUT_PROMPT: &str = "❯ ";
const INPUT_CONTINUATION: &str = "  ";
const MIN_INPUT_ROWS: usize = 3;
const PROMPT_CHROME_ROWS: u16 = 3;
const MAX_COMPLETION_ROWS: usize = 6;
const MAX_PICKER_ROWS: usize = 5;
const MAX_TODO_ROWS: usize = 5;
const CONTEXT_WARNING_BUFFER_TOKENS: i64 = 20_000;

struct WrappedInput {
    lines: Vec<Line<'static>>,
    cursor_row: usize,
}

struct WrapState {
    lines: Vec<Line<'static>>,
    cursor_row: Option<usize>,
    first_visual_line: bool,
}

#[derive(Debug, Clone, Copy)]
struct PromptLayout {
    todo_rows: u16,
    input_rows: u16,
    footer_rows: u16,
    total_height: u16,
}

fn context_warning_text(app: &App) -> Option<String> {
    if app.context_warning_suppressed {
        return None;
    }
    let usage = app.status.usage.as_ref()?;
    if usage.token_limit <= 0 {
        return None;
    }

    let warning_threshold = usage
        .token_limit
        .saturating_sub(CONTEXT_WARNING_BUFFER_TOKENS);
    if usage.current_tokens < warning_threshold {
        return None;
    }

    let percent = ((usage.token_limit.saturating_sub(usage.current_tokens) as f64
        / usage.token_limit as f64
        * 100.0)
        .round()
        .max(0.0)) as i64;
    Some(format!("{percent}% until auto-compact"))
}

fn context_footer_text(app: &App) -> String {
    let model_id = app.status.model.as_deref();
    let model = model_id
        .map(sanitize_plain)
        .unwrap_or_else(|| "auto".to_string());
    let effort = app
        .status
        .reasoning_effort
        .as_deref()
        .map(sanitize_plain)
        .unwrap_or_else(|| "model default".to_string());
    let catalog_limit = model_id
        .and_then(|id| app.models.iter().find(|model| model.id == id))
        .and_then(|model| model.capabilities.limits.as_ref())
        .and_then(|limits| limits.max_context_window_tokens)
        .filter(|limit| *limit > 0);
    let live_limit = app
        .status
        .usage
        .as_ref()
        .map(|usage| usage.token_limit)
        .filter(|limit| *limit > 0);
    let current = app
        .status
        .usage
        .as_ref()
        .map(|usage| usage.current_tokens)
        .or_else(|| {
            app.status.context_attribution.as_ref().and_then(|context| {
                (model_id == Some(context.model_id.as_str())).then_some(context.total_tokens)
            })
        });
    // The SDK's usage event reports the active session's actual model window,
    // including any context-tier selection. The catalog is only a pre-answer fallback.
    let limit = live_limit.or(catalog_limit);
    let current = current
        .filter(|tokens| *tokens >= 0)
        .map(|tokens| format!("{:.1}K", tokens as f64 / 1_000.0))
        .unwrap_or_else(|| "?.?K".to_string());
    let limit = limit
        .map(|tokens| {
            let whole = tokens / 1_000;
            let fraction = tokens % 1_000;
            if fraction == 0 {
                format!("{whole}K")
            } else {
                format!(
                    "{whole}.{}K",
                    format!("{fraction:03}").trim_end_matches('0')
                )
            }
        })
        .unwrap_or_else(|| "?K".to_string());
    format!("Context: {current}/ {limit} | {model} - {effort}")
}

fn footer_warning_stacked(app: &App, width: u16) -> bool {
    let Some(warning) = context_warning_text(app) else {
        return false;
    };
    width < 80
        || display_width(&warning) + display_width(&context_footer_text(app)) + 3 > width as usize
}

const PLAN_MODE_HINT: &str = "  ⏸ plan mode on (shift+tab to cycle)";

fn idle_hint(app: &App) -> &'static str {
    if app.plan_mode {
        PLAN_MODE_HINT
    } else {
        "  / for commands"
    }
}

fn footer_left_text(app: &App) -> Option<&'static str> {
    if app.status.busy {
        Some("  esc to interrupt")
    } else if app.input().is_empty() {
        Some(idle_hint(app))
    } else {
        None
    }
}

fn prompt_layout(app: &App, area: Rect) -> PromptLayout {
    let prompt_budget = area.height.saturating_sub(1);
    let live_meter = app
        .status
        .usage
        .as_ref()
        .is_some_and(|usage| usage.is_valid());
    let live_footer_rows = if live_meter {
        if app.show_startup_surface {
            1
        } else {
            2
        }
    } else {
        0
    };
    if prompt_budget == 0 {
        return PromptLayout {
            todo_rows: 0,
            input_rows: 0,
            footer_rows: 0,
            total_height: 0,
        };
    }

    if app.picker.is_some() {
        let picker_rows = picker_item_count(app).clamp(1, MAX_PICKER_ROWS) as u16;
        let header_rows = match app.picker {
            Some(PickerKind::Approval) => 3,
            Some(PickerKind::Sessions) => 2,
            _ => 1,
        };
        let control_rows = 1 + u16::from(matches!(app.picker, Some(PickerKind::Models)));
        let minimum_picker_rows = header_rows + 1 + control_rows;
        let footer_rows = u16::from(live_meter && prompt_budget > minimum_picker_rows);
        // An edit preview replaces the approval's one-line `⎿ details` row.
        let preview_rows = (approval_preview_lines(app, area.width).len() as u16).saturating_sub(1);
        let total_height = (picker_rows + 4 + preview_rows + footer_rows).min(prompt_budget);
        return PromptLayout {
            todo_rows: 0,
            input_rows: 0,
            footer_rows,
            total_height,
        };
    }

    let completion_rows = app
        .completion
        .as_ref()
        .filter(|completion| !completion.candidates.is_empty())
        .map(|completion| completion.candidates.len().min(MAX_COMPLETION_ROWS) as u16);
    let requested_footer_rows =
        if app.blocked || app.reconnecting || app.pending_approval().is_some() {
            0
        } else if completion_rows.is_some() {
            completion_rows.unwrap_or_default() + live_footer_rows
        } else if app.show_startup_surface {
            // Keep the startup artwork/metadata budget unchanged. The live
            // context footer starts when the startup surface is dismissed.
            let left_rows = u16::from(app.status.busy || app.input().is_empty());
            let warning_rows =
                u16::from(context_warning_text(app).is_some() && area.width < 80 && left_rows > 0);
            (left_rows + warning_rows).max(u16::from(context_warning_text(app).is_some()))
        } else if live_meter {
            live_footer_rows
        } else {
            let stacked_left = area.width < 80 && footer_left_text(app).is_some();
            1 + u16::from(stacked_left) + u16::from(footer_warning_stacked(app, area.width))
        };
    let wrapped_rows = wrap_input(
        app.input(),
        app.input_cursor_byte_offset(),
        area.width as usize,
    )
    .lines
    .len();
    let desired_input_rows = wrapped_rows.max(MIN_INPUT_ROWS) as u16;

    let desired_todo_rows = todo_live_lines(app).len().min(MAX_TODO_ROWS + 1) as u16;
    let todo_budget = prompt_budget.saturating_sub(PROMPT_CHROME_ROWS + MIN_INPUT_ROWS as u16);
    let todo_rows = if app.show_todos {
        desired_todo_rows.min(todo_budget)
    } else {
        0
    };
    let input_and_footer_budget = prompt_budget
        .saturating_sub(PROMPT_CHROME_ROWS)
        .saturating_sub(todo_rows);
    if input_and_footer_budget == 0 {
        return PromptLayout {
            todo_rows,
            input_rows: 0,
            footer_rows: 0,
            total_height: prompt_budget,
        };
    }

    let footer_rows =
        requested_footer_rows.min(input_and_footer_budget.saturating_sub(MIN_INPUT_ROWS as u16));
    let input_budget = input_and_footer_budget - footer_rows;
    let minimum_input_rows = if input_budget >= MIN_INPUT_ROWS as u16 {
        MIN_INPUT_ROWS as u16
    } else {
        1
    };
    let input_rows = desired_input_rows.min(input_budget).max(minimum_input_rows);
    PromptLayout {
        todo_rows,
        input_rows,
        footer_rows,
        total_height: todo_rows + PROMPT_CHROME_ROWS + input_rows + footer_rows,
    }
}

fn wrap_input(text: &str, cursor: usize, width: usize) -> WrappedInput {
    wrap_input_with_busy(text, cursor, width, false)
}

fn wrap_input_with_busy(text: &str, cursor: usize, width: usize, busy: bool) -> WrappedInput {
    let width = width.max(1);
    let cursor = cursor.min(text.len());
    let mut state = WrapState {
        lines: Vec::new(),
        cursor_row: None,
        first_visual_line: true,
    };
    let mut line_start = 0;

    for (line_end, character) in text.char_indices() {
        if character == '\n' {
            wrap_input_line(text, line_start, line_end, cursor, width, busy, &mut state);
            line_start = line_end + character.len_utf8();
        }
    }
    wrap_input_line(
        text,
        line_start,
        text.len(),
        cursor,
        width,
        busy,
        &mut state,
    );

    let cursor_row = state
        .cursor_row
        .unwrap_or_else(|| state.lines.len().saturating_sub(1));
    WrappedInput {
        lines: state.lines,
        cursor_row,
    }
}

fn wrap_input_line(
    text: &str,
    line_start: usize,
    line_end: usize,
    cursor: usize,
    width: usize,
    busy: bool,
    state: &mut WrapState,
) {
    let mut segment_start = line_start;
    loop {
        let is_first_line = state.first_visual_line;
        let prefix = if is_first_line {
            INPUT_PROMPT
        } else {
            INPUT_CONTINUATION
        };
        let prefix_width = display_width(prefix);
        let content_width = width.saturating_sub(prefix_width).max(1);
        let segment_end =
            segment_start + wrapped_segment_end(&text[segment_start..line_end], content_width);
        let segment = &text[segment_start..segment_end];
        let row = state.lines.len();

        if cursor >= segment_start
            && (cursor < segment_end || (cursor == segment_end && segment_end == line_end))
        {
            state.cursor_row = Some(row);
        }

        let prefix_span = if is_first_line {
            let style = if busy {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default()
            };
            Span::styled(prefix, style)
        } else {
            Span::raw(prefix)
        };
        let mut spans = vec![prefix_span];
        let cursor_in_segment = if cursor >= segment_start
            && (cursor < segment_end || (cursor == segment_end && segment_end == line_end))
        {
            Some(cursor - segment_start)
        } else {
            None
        };
        spans.extend(input_content_spans(segment, cursor_in_segment));
        state.lines.push(Line::from(spans));
        state.first_visual_line = false;

        if segment_end == line_end {
            break;
        }
        segment_start = segment_end;
    }
}

fn input_content_spans(text: &str, cursor: Option<usize>) -> Vec<Span<'static>> {
    let Some(cursor) = cursor else {
        return vec![Span::raw(text.to_string())];
    };

    let mut spans = vec![Span::raw(text[..cursor].to_string())];
    let remaining = &text[cursor..];
    if let Some(grapheme) = remaining.graphemes(true).next() {
        let grapheme_end = grapheme.len();
        if UnicodeWidthStr::width(grapheme) == 0 {
            spans.push(Span::styled(
                " ",
                Style::default().add_modifier(Modifier::REVERSED),
            ));
            spans.push(Span::raw(remaining.to_string()));
        } else {
            spans.push(Span::styled(
                grapheme.to_string(),
                Style::default().add_modifier(Modifier::REVERSED),
            ));
            spans.push(Span::raw(remaining[grapheme_end..].to_string()));
        }
    } else {
        spans.push(Span::styled(
            " ",
            Style::default().add_modifier(Modifier::REVERSED),
        ));
    }
    spans
}

fn wrapped_segment_end(text: &str, width: usize) -> usize {
    let mut display_width: usize = 0;
    let mut end = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = input_grapheme_width(grapheme);
        if end != 0 && display_width.saturating_add(grapheme_width) > width {
            break;
        }
        end += grapheme.len();
        display_width = display_width.saturating_add(grapheme_width);
        if display_width >= width {
            break;
        }
    }
    end
}

fn display_width(text: &str) -> usize {
    text.graphemes(true).map(input_grapheme_width).sum()
}

fn startup_surface_lines(app: &App, width: usize, available_rows: usize) -> Vec<Line<'static>> {
    if !app.show_startup_surface || width == 0 || available_rows == 0 {
        return Vec::new();
    }

    if width >= STARTUP_ART_WIDTH {
        if available_rows >= STARTUP_ART_ROWS {
            return startup_art_lines(app);
        }
        if available_rows >= STARTUP_COMPACT_ART_ROWS {
            // On shorter terminals keep the logo instead of replacing the
            // entire artwork with the plain metadata fallback.
            return startup_art_lines(app)
                .into_iter()
                .enumerate()
                .filter_map(|(index, line)| (!matches!(index, 2 | 7)).then_some(line))
                .collect();
        }
    }

    let model = app.status.model.as_deref().map(|id| {
        app.models
            .iter()
            .find(|model| model.id == id)
            .map(|model| sanitize_plain(&model.name))
            .unwrap_or_else(|| sanitize_plain(id))
    });
    let project = app
        .working_directory
        .file_name()
        .and_then(|name| name.to_str())
        .map(sanitize_plain)
        .filter(|name| !name.is_empty());
    let mut metadata = vec![("Version", format!("v{}", env!("CARGO_PKG_VERSION")))];
    if let Some(model) = model {
        metadata.push(("Model", model));
    }
    if let Some(project) = project {
        metadata.push(("Project", project));
    }
    if !app.toolset.is_empty() {
        metadata.push(("Tools", app.toolset.len().to_string()));
    }
    if !app.skill_selection.is_empty() {
        metadata.push(("Skills", app.skill_selection.len().to_string()));
    }

    let wordmark = "[pi]";
    let identity_width = display_width("Picopilot");
    let metadata_width = metadata
        .iter()
        .map(|(label, value)| display_width(label) + 2 + display_width(value))
        .max()
        .unwrap_or(0);
    let two_column = width >= identity_width + metadata_width + 4;
    let mut lines = if two_column {
        let rows = metadata.len().max(2);
        let mut lines = Vec::with_capacity(rows + 1);
        for index in 0..rows {
            let mut spans = if index == 0 {
                vec![Span::styled(wordmark, Style::default().fg(palette::CLAUDE))]
            } else if index == 1 {
                vec![Span::styled(
                    "Picopilot",
                    Style::default()
                        .fg(palette::CLAUDE)
                        .add_modifier(Modifier::BOLD),
                )]
            } else {
                vec![Span::raw("")]
            };
            let used = if index <= 1 {
                display_width(if index == 0 { wordmark } else { "Picopilot" })
            } else {
                0
            };
            spans.push(Span::raw(
                " ".repeat(identity_width.saturating_sub(used) + 4),
            ));
            if let Some((label, value)) = metadata.get(index) {
                spans.extend(startup_metadata_line(label, value).spans);
            }
            lines.push(Line::from(spans));
        }
        lines
    } else {
        let mut lines = Vec::new();
        if display_width(wordmark) <= width {
            lines.push(Line::from(Span::styled(
                wordmark,
                Style::default().fg(palette::CLAUDE),
            )));
        }
        lines.push(Line::from(Span::styled(
            "Picopilot",
            Style::default()
                .fg(palette::CLAUDE)
                .add_modifier(Modifier::BOLD),
        )));
        for (label, value) in &metadata {
            let value_width = width.saturating_sub(display_width(label) + 2).max(1);
            for (index, chunk) in wrap_startup_value(value, value_width).iter().enumerate() {
                if index == 0 {
                    lines.push(startup_metadata_line(label, chunk));
                } else {
                    lines.push(Line::from(vec![
                        Span::raw(" ".repeat(display_width(label) + 2)),
                        Span::styled(chunk.clone(), Style::default().fg(palette::TEXT)),
                    ]));
                }
            }
        }
        lines
    };

    if lines.len() > available_rows {
        let metadata_lines = startup_metadata_lines(&metadata, width);
        let metadata_line_count = metadata_lines.len();
        let identity_rows = if !two_column {
            if display_width(wordmark) <= width {
                2
            } else {
                1
            }
        } else {
            0
        };
        let metadata_capacity = available_rows.saturating_sub(identity_rows);
        let keep_identity = metadata_capacity >= 2;
        let visible_metadata_rows = if keep_identity {
            metadata_capacity.saturating_sub(1)
        } else {
            available_rows.saturating_sub(1)
        };

        lines = if keep_identity {
            lines.into_iter().take(identity_rows).collect()
        } else {
            Vec::new()
        };
        lines.extend(metadata_lines.into_iter().take(visible_metadata_rows));
        if visible_metadata_rows < metadata_line_count {
            lines.push(Line::from(Span::styled(
                "more in /status",
                Style::default()
                    .fg(palette::SUBTLE)
                    .add_modifier(Modifier::DIM),
            )));
        }
    }
    lines
}

const STARTUP_ART_WIDTH: usize = 69;
const STARTUP_ART_ROWS: usize = 15;
const STARTUP_COMPACT_ART_ROWS: usize = STARTUP_ART_ROWS - 2;
const STARTUP_ART_INTERIOR_WIDTH: usize = STARTUP_ART_WIDTH - 2;
const STARTUP_ART: &str = r#"┌───────────────────────────────────────────────────────────────────┐
│ PICOPILOT.EXE                                                     │
│                                                                   │
│ > INITIALIZING SYSTEM... Version: v0.1.0                          │
│ > LOADING NEURAL MODULES... Project: picopilot                    │
│ > BYPASSING SECURITY... Tools: 7                                  │
│ > ACCESS GRANTED.                                                 │
│                                                                   │
│  ██████╗ ██╗ ██████╗ ██████╗ ██████╗ ██╗██╗      ██████╗ ████████╗│
│  ██╔══██╗██║██╔════╝██╔═══██╗██╔══██╗██║██║     ██╔═══██╗╚══██╔══╝│
│  ██████╔╝██║██║     ██║   ██║██████╔╝██║██║     ██║   ██║   ██║   │
│  ██╔═══╝ ██║██║     ██║   ██║██╔═══╝ ██║██║     ██║   ██║   ██║   │
│  ██║     ██║╚██████╗╚██████╔╝██║     ██║███████╗╚██████╔╝   ██║   │
│  ╚═╝     ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚══════╝ ╚═════╝    ╚═╝   │
└───────────────────────────────────────────────────────────────────┘"#;

fn startup_art_lines(app: &App) -> Vec<Line<'static>> {
    STARTUP_ART
        .lines()
        .map(|line| match line {
            "│ > INITIALIZING SYSTEM... Version: v0.1.0                          │" => {
                startup_art_status_line(
                    " > INITIALIZING SYSTEM... Version: ",
                    &format!("v{}", env!("CARGO_PKG_VERSION")),
                )
            }
            "│ > LOADING NEURAL MODULES... Project: picopilot                    │" => {
                let project = app
                    .working_directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(sanitize_plain)
                    .map(|name| normalize_startup_art_value(&name))
                    .filter(|name| !name.is_empty())
                    .unwrap_or_default();
                startup_art_status_line(" > LOADING NEURAL MODULES... Project: ", &project)
            }
            "│ > BYPASSING SECURITY... Tools: 7                                  │" => {
                let tools = if app.toolset.is_empty() {
                    String::new()
                } else {
                    app.toolset.len().to_string()
                };
                startup_art_status_line(" > BYPASSING SECURITY... Tools: ", &tools)
            }
            _ if line.starts_with("│ > ACCESS GRANTED.") => {
                startup_art_static_status_line(" > ACCESS GRANTED.")
            }
            _ => startup_art_static_line(line),
        })
        .collect()
}

fn startup_art_static_line(line: &str) -> Line<'static> {
    if line.starts_with('┌') || line.starts_with('└') {
        return Line::from(Span::styled(
            line.to_string(),
            Style::default().fg(palette::CLAUDE),
        ));
    }

    let interior = line
        .strip_prefix('│')
        .and_then(|line| line.strip_suffix('│'));
    let Some(interior) = interior else {
        return Line::from(Span::styled(
            line.to_string(),
            Style::default().fg(palette::SUBTLE),
        ));
    };
    let interior_style = if interior.trim().is_empty() {
        Style::default().fg(palette::SUBTLE)
    } else if interior.contains("PICOPILOT.EXE") || interior.contains('█') || interior.contains('╔')
    {
        Style::default().fg(palette::CLAUDE)
    } else {
        Style::default().fg(palette::INACTIVE)
    };
    Line::from(vec![
        Span::styled("│", Style::default().fg(palette::CLAUDE)),
        Span::styled(interior.to_string(), interior_style),
        Span::styled("│", Style::default().fg(palette::CLAUDE)),
    ])
}

fn normalize_startup_art_value(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '\n' | '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}' => ' ',
            character if character.is_control() => ' ',
            character => character,
        })
        .collect()
}

fn startup_art_status_line(prefix: &str, value: &str) -> Line<'static> {
    let slot_width = STARTUP_ART_INTERIOR_WIDTH.saturating_sub(display_width(prefix));
    let value = startup_art_slot_value(value, slot_width);
    Line::from(vec![
        Span::styled("│", Style::default().fg(palette::CLAUDE)),
        Span::styled(" > ", Style::default().fg(palette::CLAUDE)),
        Span::styled(
            prefix[3..].to_string(),
            Style::default().fg(palette::INACTIVE),
        ),
        Span::styled(
            value.trim_end().to_string(),
            Style::default().fg(palette::TEXT),
        ),
        Span::styled(
            " ".repeat(value.len().saturating_sub(value.trim_end().len())),
            Style::default().fg(palette::SUBTLE),
        ),
        Span::styled("│", Style::default().fg(palette::CLAUDE)),
    ])
}

fn startup_art_static_status_line(content: &str) -> Line<'static> {
    let padding = STARTUP_ART_INTERIOR_WIDTH.saturating_sub(display_width(content));
    Line::from(vec![
        Span::styled("│", Style::default().fg(palette::CLAUDE)),
        Span::styled(" > ", Style::default().fg(palette::CLAUDE)),
        Span::styled(
            content[3..].to_string(),
            Style::default().fg(palette::INACTIVE),
        ),
        Span::styled(" ".repeat(padding), Style::default().fg(palette::SUBTLE)),
        Span::styled("│", Style::default().fg(palette::CLAUDE)),
    ])
}

fn startup_art_slot_value(value: &str, width: usize) -> String {
    if display_width(value) <= width {
        return format!(
            "{value}{}",
            " ".repeat(width.saturating_sub(display_width(value)))
        );
    }

    let ellipsis = "...";
    let content_width = width.saturating_sub(display_width(ellipsis));
    let mut clipped = String::new();
    let mut clipped_width: usize = 0;
    for grapheme in value.graphemes(true) {
        let grapheme_width = input_grapheme_width(grapheme);
        if clipped_width.saturating_add(grapheme_width) > content_width {
            break;
        }
        clipped.push_str(grapheme);
        clipped_width += grapheme_width;
    }
    clipped.push_str(ellipsis);
    clipped.push_str(&" ".repeat(width.saturating_sub(display_width(&clipped))));
    clipped
}

fn startup_metadata_lines(metadata: &[(&str, String)], width: usize) -> Vec<Line<'static>> {
    metadata
        .iter()
        .flat_map(|(label, value)| {
            let value_width = width.saturating_sub(display_width(label) + 2).max(1);
            wrap_startup_value(value, value_width)
                .into_iter()
                .enumerate()
                .map(|(index, chunk)| {
                    if index == 0 {
                        startup_metadata_line(label, &chunk)
                    } else {
                        Line::from(vec![
                            Span::raw(" ".repeat(display_width(label) + 2)),
                            Span::styled(chunk, Style::default().fg(palette::TEXT)),
                        ])
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn startup_metadata_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label}:"), Style::default().fg(palette::SUBTLE)),
        Span::raw(" "),
        Span::styled(value.to_string(), Style::default().fg(palette::TEXT)),
    ])
}

fn wrap_startup_value(value: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut line_width = 0;
    for grapheme in value.graphemes(true) {
        let grapheme_width = input_grapheme_width(grapheme);
        if !line.is_empty() && line_width + grapheme_width > width {
            lines.push(line);
            line = String::new();
            line_width = 0;
        }
        line.push_str(grapheme);
        line_width += grapheme_width;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn input_grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        4
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

fn cursor_scroll_start(cursor_row: usize, total_rows: usize, visible_rows: usize) -> usize {
    let visible_rows = visible_rows.max(1);
    cursor_row
        .saturating_sub(visible_rows / 2)
        .min(total_rows.saturating_sub(visible_rows))
}

fn input_box(app: &App, area: Rect) -> Paragraph<'static> {
    if app.blocked {
        return Paragraph::new("Session ended. Press Ctrl+X to close.")
            .style(Style::default().fg(Color::Rgb(255, 117, 117)))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Rgb(255, 117, 117)))
                    .title("session ended"),
            );
    }

    if app.reconnecting {
        return Paragraph::new("Connection lost; reconnecting. Input is paused.")
            .style(Style::default().fg(Color::Rgb(242, 204, 96)))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Rgb(242, 177, 94)))
                    .title("reconnecting"),
            )
            .wrap(Wrap { trim: false });
    }

    let wrapped = wrap_input_with_busy(
        app.input(),
        app.input_cursor_byte_offset(),
        area.width as usize,
        app.status.busy,
    );
    let visible_lines = area.height.saturating_sub(2).max(1) as usize;
    let scroll = cursor_scroll_start(wrapped.cursor_row, wrapped.lines.len(), visible_lines);

    Paragraph::new(wrapped.lines)
        .block(
            Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_style(Style::default().fg(palette::PROMPT_BORDER)),
        )
        .scroll((scroll.min(u16::MAX as usize) as u16, 0))
}

fn draw_prompt(frame: &mut Frame, app: &App, area: Rect, layout: PromptLayout) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    if app.picker.is_some() {
        let picker_area = Rect::new(
            area.x,
            area.y,
            area.width,
            area.height.saturating_sub(layout.footer_rows),
        );
        draw_inline_picker(frame, app, picker_area);
        if layout.footer_rows > 0 {
            let footer_area = Rect::new(area.x, picker_area.bottom(), area.width, 1);
            frame.render_widget(prompt_footer(app, footer_area), footer_area);
        }
        return;
    }

    if layout.todo_rows > 0 {
        let todo_area = Rect::new(area.x, area.y, area.width, layout.todo_rows);
        frame.render_widget(Paragraph::new(todo_live_lines(app)), todo_area);
    }
    let prompt_area = Rect::new(
        area.x,
        area.y.saturating_add(layout.todo_rows),
        area.width,
        area.height.saturating_sub(layout.todo_rows),
    );

    let input_y = prompt_area.y.saturating_add(1).min(prompt_area.bottom());
    let input_height = layout
        .input_rows
        .saturating_add(2)
        .min(prompt_area.bottom().saturating_sub(input_y));
    if input_height == 0 {
        return;
    }
    let input_area = Rect::new(area.x, input_y, area.width, input_height);
    frame.render_widget(input_box(app, input_area), input_area);

    let footer_y = input_area.bottom();
    let footer_height = layout
        .footer_rows
        .min(prompt_area.bottom().saturating_sub(footer_y));
    if footer_height == 0 {
        return;
    }
    let footer_area = Rect::new(area.x, footer_y, area.width, footer_height);
    if app
        .completion
        .as_ref()
        .is_some_and(|completion| !completion.candidates.is_empty())
    {
        let has_meter = app
            .status
            .usage
            .as_ref()
            .is_some_and(|usage| usage.is_valid());
        let requested_live_footer_height = if has_meter {
            if app.show_startup_surface {
                1
            } else {
                2
            }
        } else {
            0
        };
        let live_footer_height = requested_live_footer_height.min(footer_area.height);
        let completion_height = footer_area.height.saturating_sub(live_footer_height);
        if has_meter && completion_height > 0 {
            draw_completion(
                frame,
                app,
                Rect::new(
                    footer_area.x,
                    footer_area.y,
                    footer_area.width,
                    completion_height,
                ),
            );
            let hint_area = Rect::new(
                footer_area.x,
                footer_area.y + completion_height,
                footer_area.width,
                live_footer_height,
            );
            frame.render_widget(prompt_footer(app, hint_area), hint_area);
        } else if has_meter {
            frame.render_widget(prompt_footer(app, footer_area), footer_area);
        } else {
            draw_completion(frame, app, footer_area);
        }
    } else {
        frame.render_widget(prompt_footer(app, footer_area), footer_area);
    }
}

fn todo_live_lines(app: &App) -> Vec<Line<'static>> {
    let Some(todos) = app.todos.as_ref() else {
        return vec![Line::from(Span::styled(
            "Fleet todos unavailable.",
            Style::default().fg(palette::INACTIVE),
        ))];
    };

    let rows = todos.rows.iter().collect::<Vec<_>>();
    if rows.is_empty() {
        return vec![Line::from(Span::styled(
            "Fleet todos: no pending work.",
            Style::default().fg(palette::INACTIVE),
        ))];
    }

    let mut lines = vec![Line::from(Span::styled(
        "Fleet todos",
        Style::default()
            .fg(palette::TEXT)
            .add_modifier(Modifier::BOLD),
    ))];
    let visible_rows = if rows.len() > MAX_TODO_ROWS {
        MAX_TODO_ROWS.saturating_sub(1)
    } else {
        MAX_TODO_ROWS
    };
    for row in rows.iter().take(visible_rows) {
        let (marker, style) = todo_status_marker(&row.status);
        lines.push(Line::from(vec![
            Span::styled(format!("  {marker} "), style),
            Span::styled(
                sanitize_plain(&row.title),
                Style::default().fg(palette::TEXT),
            ),
        ]));
    }

    if rows.len() > visible_rows {
        let hidden = &rows[visible_rows..];
        let pending = hidden
            .iter()
            .filter(|row| {
                !todo_status_is_finished(&row.status) && !todo_status_is_in_progress(&row.status)
            })
            .count();
        let in_progress = hidden
            .iter()
            .filter(|row| todo_status_is_in_progress(&row.status))
            .count();
        if pending > 0 || in_progress > 0 {
            lines.push(Line::from(Span::styled(
                format!(" … +{pending} pending, {in_progress} in progress"),
                Style::default().fg(palette::INACTIVE),
            )));
        }
    }
    lines
}

fn todo_status_is_finished(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "complete" | "done" | "cancelled" | "canceled"
    )
}

fn todo_status_is_in_progress(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "in_progress" | "in-progress" | "in progress" | "working"
    )
}

fn todo_status_marker(status: &str) -> (&'static str, Style) {
    if todo_status_is_finished(status) {
        ("✓", Style::default().fg(palette::SUCCESS))
    } else if todo_status_is_in_progress(status) {
        ("◼", Style::default().fg(palette::SUGGESTION))
    } else {
        ("◻", Style::default().fg(palette::INACTIVE))
    }
}

fn picker_item_count(app: &App) -> usize {
    match app.picker {
        Some(PickerKind::Sessions) => app.sessions.len(),
        Some(PickerKind::Models) => app.models.len(),
        Some(PickerKind::Tools) => TOOL_COUNT,
        Some(PickerKind::Agents) => app.agents.len() + 1,
        Some(PickerKind::Skills) => app.skill_catalog.skills().len(),
        Some(PickerKind::Approval) => app.approval_choice_count(),
        None => 0,
    }
}

/// Diff rows shown in an edit approval prompt (Claude's `Edit file` preview).
const APPROVAL_PREVIEW_ROWS: usize = 12;

fn approval_preview_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    app.pending_approval()
        .and_then(|request| request.preview.as_deref())
        .map(|diff| {
            crate::screen_model::render_approval_diff(
                &sanitize_plain(diff),
                width as usize,
                APPROVAL_PREVIEW_ROWS,
            )
        })
        .unwrap_or_default()
}

fn draw_inline_picker(frame: &mut Frame, app: &App, area: Rect) {
    let Some(picker) = app.picker else {
        return;
    };
    let item_count = picker_item_count(app);
    let position = if item_count == 0 {
        0
    } else {
        app.selected_item.saturating_add(1).min(item_count)
    };
    let title = match picker {
        PickerKind::Sessions => format!(
            "Select a session to resume ({} of {}):",
            position, item_count
        ),
        PickerKind::Models => format!("Select a model ({} of {}):", position, item_count),
        PickerKind::Agents => format!("Select an agent ({} of {}):", position, item_count),
        PickerKind::Tools if item_count > MAX_PICKER_ROWS => {
            format!("Select tools ({} of {}):", position, item_count)
        }
        PickerKind::Tools => "Select tools:".to_string(),
        PickerKind::Skills if item_count > MAX_PICKER_ROWS => {
            format!("Select skills ({} of {}):", position, item_count)
        }
        PickerKind::Skills => "Select skills:".to_string(),
        PickerKind::Approval => String::new(),
    };

    let mut lines = if let PickerKind::Approval = picker {
        if let Some(request) = app.pending_approval() {
            let tool_name = if request.category == crate::permissions::ApprovalCategory::Shell {
                "Bash".to_string()
            } else if request.category == crate::permissions::ApprovalCategory::Edit {
                "Update".to_string()
            } else {
                tool_user_facing_name(&sanitize_plain(&request.tool_name))
            };
            let details = sanitize_plain(&request.details).replace(['\r', '\n'], " ");
            let preview = approval_preview_lines(app, area.width);
            if request.category == crate::permissions::ApprovalCategory::Edit || !preview.is_empty()
            {
                let path = std::path::Path::new(&details)
                    .strip_prefix(&app.working_directory)
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| details.clone());
                // The transcript already shows `Update(path)`; title the box like Claude does.
                let _ = tool_name;
                let mut lines = vec![Line::from(vec![
                    Span::styled(
                        " Edit file ",
                        Style::default()
                            .fg(palette::PERMISSION)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(path.clone(), Style::default().fg(palette::TEXT)),
                ])];
                lines.extend(preview);
                lines.push(Line::from(Span::styled(
                    format!("  Do you want to make this edit to {path}?"),
                    Style::default().fg(palette::TEXT),
                )));
                lines
            } else {
                vec![
                    Line::from(vec![
                        Span::styled(
                            format!("{} ", crate::screen_model::ToolPlatform::current().dot()),
                            Style::default().fg(palette::PERMISSION),
                        ),
                        Span::styled(
                            format!("{tool_name}({details})"),
                            Style::default().fg(palette::TEXT),
                        ),
                    ]),
                    Line::from(Span::styled(
                        format!("  ⎿  {details}"),
                        Style::default().fg(palette::INACTIVE),
                    )),
                    Line::from(Span::styled(
                        "  Allow this tool call?",
                        Style::default().fg(palette::TEXT),
                    )),
                ]
            }
        } else {
            Vec::new()
        }
    } else {
        vec![Line::from(Span::styled(
            title,
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(Modifier::BOLD),
        ))]
    };
    if matches!(picker, PickerKind::Sessions) {
        let prefix_width = 6 + item_count.max(1).to_string().len();
        lines.push(Line::from(vec![
            Span::styled(
                format!("{}Updated", " ".repeat(prefix_width)),
                Style::default().fg(palette::INACTIVE),
            ),
            Span::raw("                   "),
            Span::styled("Session Title", Style::default().fg(palette::INACTIVE)),
        ]));
    }
    let trailing_rows = 1 + usize::from(matches!(picker, PickerKind::Models));
    let visible_count = item_count.clamp(1, MAX_PICKER_ROWS).min(
        (area.height as usize)
            .saturating_sub(lines.len() + trailing_rows)
            .max(1),
    );
    let first_visible = app
        .picker_window_start
        .min(app.selected_item)
        .max(
            app.selected_item
                .saturating_sub(visible_count.saturating_sub(1)),
        )
        .min(item_count.saturating_sub(visible_count));
    let last_visible = (first_visible + visible_count).min(item_count);
    let index_width = item_count.max(1).to_string().len();
    for index in first_visible..last_visible {
        let indicator = if index == app.selected_item {
            "❯"
        } else if index == first_visible && first_visible > 0 {
            "↑"
        } else if index + 1 == last_visible && last_visible < item_count {
            "↓"
        } else {
            " "
        };
        let indicator_style = if indicator == "❯" {
            Style::default().fg(palette::SUGGESTION)
        } else {
            Style::default().fg(palette::INACTIVE)
        };
        let label_style = if index == app.selected_item {
            Style::default().fg(palette::SUGGESTION)
        } else {
            Style::default().fg(palette::TEXT)
        };
        let index_prefix = format!("{:>index_width$}.", index + 1);
        let mut spans = vec![
            Span::styled(indicator, indicator_style),
            Span::raw("  "),
            Span::styled(index_prefix, Style::default().fg(palette::INACTIVE)),
            Span::raw("  "),
        ];
        match picker {
            PickerKind::Sessions => {
                let session = &app.sessions[index];
                let updated = truncate_tail(&sanitize_plain(&session.modified_time), 24);
                let summary = session
                    .summary
                    .as_deref()
                    .map(sanitize_plain)
                    .unwrap_or_else(|| "untitled session".to_string());
                spans.push(Span::styled(format!("{updated:<24}"), label_style));
                spans.push(Span::raw("  "));
                spans.push(Span::styled(summary, label_style));
            }
            PickerKind::Models => {
                let model = &app.models[index];
                spans.push(Span::styled(
                    model_picker_row_for(model, app.is_local_model(&model.id)),
                    label_style,
                ));
                if app.status.model.as_deref() == Some(model.id.as_str()) {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled("✓", Style::default().fg(palette::SUCCESS)));
                }
            }
            PickerKind::Agents => {
                let agent = index.checked_sub(1).and_then(|index| app.agents.get(index));
                let name = agent
                    .map(|agent| {
                        if agent.display_name.is_empty() {
                            agent.name.as_str()
                        } else {
                            agent.display_name.as_str()
                        }
                    })
                    .unwrap_or("default");
                spans.push(Span::styled(sanitize_plain(name), label_style));
                if let Some(agent) = agent {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        sanitize_plain(&agent.description),
                        Style::default().fg(palette::INACTIVE),
                    ));
                }
                if agent.map(|agent| agent.id.as_str()) == app.active_agent.as_deref() {
                    spans.push(Span::styled("  ✓", Style::default().fg(palette::SUCCESS)));
                }
            }
            PickerKind::Tools => {
                let selected = app.picker_toolset.contains_at(index);
                spans.push(Span::styled(
                    if selected { "[✓]" } else { "[ ]" },
                    if selected {
                        Style::default().fg(palette::SUCCESS)
                    } else {
                        Style::default().fg(palette::TEXT)
                    },
                ));
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    CANONICAL_TOOLS.get(index).copied().unwrap_or_default(),
                    label_style,
                ));
            }
            PickerKind::Skills => {
                let skill = &app.skill_catalog.skills()[index];
                let selected = app.picker_skill_selection.contains(&skill.name);
                spans.push(Span::styled(
                    if selected { "[✓]" } else { "[ ]" },
                    if selected {
                        Style::default().fg(palette::SUCCESS)
                    } else {
                        Style::default().fg(palette::TEXT)
                    },
                ));
                spans.push(Span::raw("  "));
                spans.push(Span::styled(sanitize_plain(&skill.name), label_style));
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    sanitize_plain(&skill.description),
                    Style::default().fg(palette::INACTIVE),
                ));
            }
            PickerKind::Approval => {
                let edit = app.pending_approval().is_some_and(|request| {
                    request.category == crate::permissions::ApprovalCategory::Edit
                });
                let label = match (index, edit) {
                    (0, true) => "Yes",
                    (1, true) => "No",
                    (2, true) => "Yes, allow all edits this session",
                    (0, false) => "Allow once",
                    (1, false) => "Deny",
                    (2, false) => "Trust for this session",
                    _ => "",
                };
                spans.push(Span::styled(label, label_style));
            }
        }
        lines.push(Line::from(spans));
    }

    if matches!(picker, PickerKind::Models) {
        let reasoning_effort = app
            .picker_reasoning_effort
            .as_deref()
            .unwrap_or("model default");
        let context_tier = app
            .picker_context_tier
            .as_deref()
            .unwrap_or("model default");
        lines.push(Line::from(vec![
            Span::styled("  Reasoning: ", Style::default().fg(palette::INACTIVE)),
            Span::styled(reasoning_effort, Style::default().fg(palette::TEXT)),
            Span::styled("  Context: ", Style::default().fg(palette::INACTIVE)),
            Span::styled(context_tier, Style::default().fg(palette::TEXT)),
        ]));
    }

    if item_count == 0 {
        lines.push(Line::from(Span::styled(
            "  No entries available.",
            Style::default().fg(palette::INACTIVE),
        )));
    }
    if area.height as usize > lines.len() {
        let controls = if matches!(picker, PickerKind::Models) {
            "  Up/Down to select · Left/Right to adjust · Enter to confirm · Esc to cancel"
        } else {
            "  ↑/↓ to select · Enter to confirm · Esc to cancel"
        };
        lines.push(Line::from(Span::styled(
            controls,
            Style::default().fg(palette::INACTIVE),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn prompt_footer(app: &App, area: Rect) -> Paragraph<'static> {
    if app.show_startup_surface {
        return startup_prompt_footer(app, area);
    }
    if let Some(usage) = app.status.usage.as_ref().filter(|usage| usage.is_valid()) {
        return live_context_footer(app, area, usage);
    }
    let left = footer_left_text(app);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let warning = context_warning_text(app);
    if area.width < 80 {
        let mut lines = Vec::new();
        // Keep the context summary on the last available row. When vertical
        // space is tight, discard the hint before the compact warning.
        if area.height >= 2 + u16::from(warning.is_some()) {
            if let Some(left) = left {
                lines.push(Line::from(Span::styled(
                    truncate_tail(left, area.width as usize),
                    dim,
                )));
            }
        }
        if area.height >= 2 {
            if let Some(warning) = warning {
                lines.push(Line::from(Span::styled(
                    truncate_tail(&format!("  {warning}"), area.width as usize),
                    dim,
                )));
            }
        }
        let right_padding = 2usize.min(area.width as usize);
        let right = truncate_tail(
            &context_footer_text(app),
            (area.width as usize).saturating_sub(right_padding),
        );
        let padding = (area.width as usize)
            .saturating_sub(display_width(&right))
            .saturating_sub(right_padding);
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(padding)),
            Span::styled(right, dim),
            Span::raw(" ".repeat(right_padding)),
        ]));
        return Paragraph::new(lines);
    }
    let right_padding = 2usize.min(area.width as usize);
    let right = truncate_tail(
        &context_footer_text(app),
        (area.width as usize).saturating_sub(right_padding),
    );
    let stacked = footer_warning_stacked(app, area.width);
    let inline_warning = warning.as_deref().filter(|_| !stacked);
    let warning_width = inline_warning
        .map(|text| display_width(text) + 1)
        .unwrap_or_default();
    let left_budget = (area.width as usize)
        .saturating_sub(warning_width)
        .saturating_sub(display_width(&right))
        .saturating_sub(right_padding);
    let left = left
        .map(|left| truncate_tail(left, left_budget.saturating_sub(1)))
        .unwrap_or_default();
    let left_width = display_width(&left);
    let padding = (area.width as usize)
        .saturating_sub(left_width)
        .saturating_sub(warning_width)
        .saturating_sub(display_width(&right))
        .saturating_sub(right_padding);
    let mut spans = vec![Span::styled(left, dim), Span::raw(" ".repeat(padding))];
    if let Some(warning) = inline_warning {
        spans.push(Span::styled(warning.to_string(), dim));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(right, dim));
    spans.push(Span::raw(" ".repeat(right_padding)));
    let mut lines = vec![Line::from(spans)];
    if stacked && area.height >= 2 {
        if let Some(warning) = warning {
            lines.push(Line::from(Span::styled(
                truncate_tail(&format!("  {warning}"), area.width as usize),
                dim,
            )));
        }
    }
    Paragraph::new(lines)
}

fn startup_prompt_footer(app: &App, area: Rect) -> Paragraph<'static> {
    let left = footer_left_text(app);
    let warning = context_warning_text(app);
    let dim = Style::default().add_modifier(Modifier::DIM);
    if area.width < 80 {
        let has_left = left.is_some();
        let mut lines = Vec::new();
        if let Some(left) = left {
            lines.push(Line::from(Span::styled(
                truncate_tail(left, area.width as usize),
                dim,
            )));
        }
        if let Some(warning) = warning.filter(|_| area.height >= 2 || !has_left) {
            lines.push(Line::from(Span::styled(
                truncate_tail(&format!("  {warning}"), area.width as usize),
                dim,
            )));
        }
        return Paragraph::new(lines);
    }

    let right_padding = 2usize.min(area.width as usize);
    let warning = warning
        .map(|text| truncate_tail(&text, (area.width as usize).saturating_sub(right_padding)));
    let warning_width = warning.as_deref().map(display_width).unwrap_or_default();
    let left = left
        .map(|text| {
            truncate_tail(
                text,
                (area.width as usize)
                    .saturating_sub(warning_width)
                    .saturating_sub(right_padding),
            )
        })
        .unwrap_or_default();
    let padding = (area.width as usize)
        .saturating_sub(display_width(&left))
        .saturating_sub(warning_width)
        .saturating_sub(right_padding);
    let mut spans = vec![Span::styled(left, dim), Span::raw(" ".repeat(padding))];
    if let Some(warning) = warning {
        spans.push(Span::styled(warning, dim));
    }
    spans.push(Span::raw(" ".repeat(right_padding)));
    Paragraph::new(Line::from(spans))
}

fn live_context_footer(app: &App, area: Rect, usage: &UsageSnapshot) -> Paragraph<'static> {
    let width = area.width as usize;
    let dim = Style::default().add_modifier(Modifier::DIM);
    let percent = format!(
        "{:.1}%",
        usage.current_tokens as f64 * 100.0 / usage.token_limit as f64
    );
    let active = if app.picker.is_some() {
        "Enter/Esc"
    } else if app.completion.is_some() {
        "Tab/Esc"
    } else if app.status.busy {
        "esc to interrupt"
    } else {
        ""
    };
    let left = truncate_tail(active, width);
    let available = width.saturating_sub(display_width(&left) + usize::from(!left.is_empty()));
    if display_width(&percent) > available {
        return Paragraph::new(Line::from(Span::styled(left, dim)));
    }
    let mut label = percent;
    if usage.current_tokens > usage.token_limit && available >= display_width(&label) + 5 {
        label.push_str(" over");
    }
    if app.status.context_refresh_failed && app.status.context_attribution.is_some() {
        if available >= display_width(&label) + 6 {
            label.push_str(" stale");
        } else if available > display_width(&label) {
            label.push('*');
        }
    }
    let capacity = available.saturating_sub(display_width(&label) + 1).min(20);
    let capacity = if capacity >= 5 { capacity } else { 0 };
    let mut meter = Vec::new();
    if capacity > 0 {
        let amounts = app
            .status
            .context_attribution
            .as_ref()
            .filter(|context| context.has_valid_total())
            .and_then(|context| context.measured_categories());
        let allocation =
            context_cell_allocation(usage.current_tokens, usage.token_limit, amounts, capacity);
        for (index, count) in allocation.into_iter().enumerate() {
            let color = palette::CONTEXT_CATEGORIES
                .get(index)
                .map_or(palette::TEXT, |category| category.1);
            meter.push(Span::styled("⛁".repeat(count), Style::default().fg(color)));
        }
        let used = meter.iter().map(|span| span.width()).sum::<usize>();
        meter.push(Span::styled(
            "⛶".repeat(capacity - used),
            Style::default()
                .fg(palette::PROMPT_BORDER)
                .add_modifier(Modifier::DIM),
        ));
        meter.push(Span::raw(" "));
    }
    meter.push(Span::styled(label, dim));
    let meter_width = meter.iter().map(|span| span.width()).sum::<usize>();
    let left_budget = width.saturating_sub(meter_width + 1);
    let mut left = left;
    if let Some(warning) = context_warning_text(app) {
        let remaining =
            left_budget.saturating_sub(display_width(&left) + usize::from(!left.is_empty()));
        if remaining >= warning.split_whitespace().next().map_or(0, display_width) + 2 {
            if !left.is_empty() {
                left.push(' ');
            }
            left.push_str(&truncate_tail(&warning, remaining));
        }
    }
    if active.is_empty() && app.input().is_empty() {
        let hint = idle_hint(app);
        if display_width(&left) + display_width(hint) <= left_budget {
            left.push_str(hint);
        } else if left.is_empty() {
            left = truncate_tail(hint, left_budget);
        }
    }
    let padding = width.saturating_sub(display_width(&left) + meter_width);
    let mut spans = vec![Span::styled(left, dim), Span::raw(" ".repeat(padding))];
    spans.extend(meter);
    let meter_line = Line::from(spans);
    let context = context_footer_text(app);
    let right_padding = 2usize.min(width);
    let right = truncate_tail(&context, width.saturating_sub(right_padding));
    let context_padding = width
        .saturating_sub(display_width(&right))
        .saturating_sub(right_padding);
    let context_line = Line::from(vec![
        Span::raw(" ".repeat(context_padding)),
        Span::styled(right, dim),
        Span::raw(" ".repeat(right_padding)),
    ]);
    Paragraph::new(vec![meter_line, context_line])
}

fn draw_completion(frame: &mut Frame, app: &App, footer_area: Rect) {
    let Some(completion) = app.completion.as_ref() else {
        return;
    };
    if completion.candidates.is_empty() || footer_area.width == 0 || footer_area.height == 0 {
        return;
    }

    let visible_count = completion
        .candidates
        .len()
        .min(MAX_COMPLETION_ROWS)
        .min(footer_area.height as usize);
    if visible_count == 0 {
        return;
    }
    let first_visible = completion
        .selected_item
        .saturating_sub(visible_count / 2)
        .min(completion.candidates.len().saturating_sub(visible_count));
    let available_width = footer_area.width as usize;
    let command_column_width = (available_width.saturating_sub(2).saturating_mul(40) / 100).max(1);
    let lines = completion
        .candidates
        .iter()
        .enumerate()
        .skip(first_visible)
        .take(visible_count)
        .map(|(index, candidate)| {
            let command = truncate_tail(&sanitize_plain(&candidate.command), command_column_width);
            let command_padding = command_column_width.saturating_sub(display_width(&command));
            let mut row = format!("  {command}{}", " ".repeat(command_padding));
            let description = collapsed_whitespace(&sanitize_plain(&candidate.description));
            let separator_width = usize::from(!description.is_empty());
            let description_width = available_width
                .saturating_sub(display_width(&row))
                .saturating_sub(separator_width);
            if !description.is_empty() && description_width > 0 {
                row.push(' ');
                row.push_str(&truncate_tail(&description, description_width));
            }
            let style = if index == completion.selected_item {
                Style::default().fg(palette::SUGGESTION)
            } else {
                Style::default().fg(palette::INACTIVE)
            };
            Line::from(Span::styled(row, style))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), footer_area);
}

fn collapsed_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_tail(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }

    let content_width = width - 1;
    let mut result = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if used + grapheme_width > content_width {
            break;
        }
        result.push_str(grapheme);
        used += grapheme_width;
    }
    result.push('…');
    result
}

fn model_picker_row_for(model: &Model, is_local: bool) -> String {
    format!(
        "{:<28}  {:<21}  {} tokens",
        sanitize_plain(&model.name),
        model_cost_label_for(model, is_local),
        model_context_label(model)
    )
}

fn model_cost_label_for(model: &Model, is_local: bool) -> String {
    if is_local {
        return "local".to_string();
    }

    if let Some((input, output)) = model
        .billing
        .as_ref()
        .and_then(|billing| billing.token_prices.as_ref())
        .and_then(token_prices_usd_per_million)
    {
        return format!("${input:.2} in / ${output:.2} out");
    }

    let category = serde_json::to_value(model).ok().and_then(|value| {
        value
            .get("modelPickerPriceCategory")
            .and_then(|category| category.as_str())
            .map(str::to_owned)
    });
    match category.as_deref() {
        Some("low" | "medium" | "high") => category.expect("matched category is present"),
        Some("very_high") => "very high".to_string(),
        _ => model
            .billing
            .as_ref()
            .and_then(|billing| billing.multiplier)
            .map(|multiplier| format!("{multiplier}x"))
            .unwrap_or_else(|| "unknown".to_string()),
    }
}

fn token_prices_usd_per_million(
    prices: &copilot_sdk::types::ModelBillingTokenPrices,
) -> Option<(f64, f64)> {
    let batch_size = prices.batch_size.filter(|batch_size| *batch_size > 0)? as f64;
    let (input, output) = prices.input_price.zip(prices.output_price)?;
    let credits_per_million = 1_000_000.0 / batch_size;
    Some((
        input * credits_per_million / 100.0,
        output * credits_per_million / 100.0,
    ))
}

fn model_context_label(model: &Model) -> String {
    model
        .capabilities
        .limits
        .as_ref()
        .and_then(|limits| limits.max_context_window_tokens)
        .map(format_count)
        .unwrap_or_else(|| "unknown".to_string())
}

fn status_detail_lines(app: &App) -> Vec<Line<'static>> {
    let session_id = app.session_id.as_deref().unwrap_or("unknown");
    let working_directory = app.working_directory.display().to_string();
    let model = app
        .status
        .model
        .as_deref()
        .map(sanitize_plain)
        .unwrap_or_else(|| "auto".to_string());
    let enabled_tools = app.toolset.len();
    let disabled_tools = TOOL_COUNT.saturating_sub(enabled_tools);
    let enabled_skills = app.skill_selection.len();
    let disabled_skills = app
        .skill_catalog
        .skills()
        .len()
        .saturating_sub(enabled_skills);

    vec![
        status_property_line("Version", env!("CARGO_PKG_VERSION")),
        status_property_line("Session ID", session_id),
        status_property_line("cwd", &working_directory),
        Line::default(),
        status_property_line("Model", &model),
        status_count_line("Tools", enabled_tools, disabled_tools, "/tools"),
        status_count_line("Skills", enabled_skills, disabled_skills, "/skills"),
    ]
}

fn status_property_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{label}:"),
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(sanitize_plain(value), Style::default().fg(palette::TEXT)),
    ])
}

fn status_count_line(label: &str, enabled: usize, disabled: usize, command: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{label}:"),
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{enabled} enabled"),
            Style::default().fg(palette::SUCCESS),
        ),
        Span::raw(", "),
        Span::styled(
            format!("{disabled} disabled"),
            Style::default().fg(palette::INACTIVE),
        ),
        Span::styled(
            format!(" · {command}"),
            Style::default()
                .fg(palette::INACTIVE)
                .add_modifier(Modifier::DIM),
        ),
    ])
}

fn context_cell_allocation(
    used: i64,
    limit: i64,
    amounts: Option<[i64; 5]>,
    capacity: usize,
) -> [usize; 6] {
    let mut tokens = [0; 6];
    if let Some(amounts) = amounts.filter(|amounts| amounts.iter().sum::<i64>() <= used) {
        tokens[..5].copy_from_slice(&amounts);
    }
    tokens[5] = used - tokens[..5].iter().sum::<i64>();
    let denominator = i128::from(limit.max(used));
    let numerators = tokens.map(|tokens| i128::from(tokens) * capacity as i128);
    let mut counts = numerators.map(|numerator| (numerator / denominator) as usize);
    let used_cells =
        ((i128::from(used) * capacity as i128 * 2 + denominator) / (denominator * 2)) as usize;
    let mut order = [0, 1, 2, 3, 4, 5];
    order.sort_by(|left, right| {
        (numerators[*right] % denominator)
            .cmp(&(numerators[*left] % denominator))
            .then_with(|| left.cmp(right))
    });
    for index in order
        .into_iter()
        .take(used_cells.saturating_sub(counts.iter().sum()))
    {
        counts[index] += 1;
    }
    counts
}

fn context_detail_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(
        "Context Usage",
        Style::default().add_modifier(Modifier::BOLD),
    )];
    let live = app.status.usage.as_ref().filter(|usage| usage.is_valid());
    let context = app.status.context_attribution.as_ref();
    let snapshot = context.filter(|context| context.has_valid_total());
    let totals = live
        .map(|usage| (usage.current_tokens, usage.token_limit))
        .or_else(|| snapshot.map(|context| (context.total_tokens, context.prompt_token_limit)));
    if let Some((used, limit)) = totals {
        let metadata = usage_line(format!(
            "{} · {}/{} tokens ({:.1}%){}",
            sanitize_plain(
                snapshot
                    .map(|context| context.model_id.as_str())
                    .or(app.status.model.as_deref())
                    .unwrap_or("auto")
            ),
            format_count(used),
            format_count(limit),
            used as f64 * 100.0 / limit as f64,
            if used > limit { " · Over limit" } else { "" }
        ));
        let large = limit >= 1_000_000;
        let (columns, rows) = if width < 80 {
            (5, if large { 10 } else { 5 })
        } else {
            (if large { 20 } else { 10 }, 10)
        };
        let capacity = columns * rows;
        let tokens_per_cell = limit.max(used) as f64 / capacity as f64;
        let mut cells = Vec::new();
        let mut legend = vec![metadata, Line::default()];
        if app.status.context_refresh_failed && context.is_some() {
            legend.push(usage_line("Attribution stale"));
        }
        if live.is_none() {
            legend.push(usage_line("Attribution snapshot · Live usage unavailable"));
        }
        let amounts = snapshot.and_then(|context| context.measured_categories());
        let category_total = amounts.map(|amounts| amounts.iter().sum::<i64>());
        let conflict = category_total.is_some_and(|total| total > used);
        let allocation = context_cell_allocation(used, limit, amounts, capacity);
        if amounts.is_none() {
            legend.push(usage_line("Breakdown unavailable"));
        } else {
            legend.push(Line::styled(
                if conflict {
                    if live.is_some() {
                        "Category snapshot exceeds live usage; pending refresh"
                    } else {
                        "Category snapshot exceeds attribution total; pending refresh"
                    }
                } else {
                    "Measured category snapshot"
                },
                Style::default()
                    .fg(palette::INACTIVE)
                    .add_modifier(Modifier::DIM | Modifier::ITALIC),
            ));
        }
        for (index, &(label, color)) in palette::CONTEXT_CATEGORIES.iter().enumerate() {
            let Some(tokens) = amounts.map(|amounts| amounts[index]) else {
                continue;
            };
            for index in 0..allocation[index] {
                let fullness = (tokens as f64 / tokens_per_cell - index as f64).min(1.0);
                cells.push(Span::styled(
                    if fullness >= 0.7 { "⛁ " } else { "⛀ " },
                    Style::default().fg(color),
                ));
            }
            legend.push(Line::from(vec![
                Span::styled("⛁ ", Style::default().fg(color)),
                Span::raw(format!("{label}: ")),
                Span::styled(
                    format!(
                        "{} tokens ({:.1}%)",
                        format_count(tokens),
                        tokens as f64 * 100.0 / limit as f64
                    ),
                    Style::default()
                        .fg(palette::INACTIVE)
                        .add_modifier(Modifier::DIM),
                ),
            ]));
        }
        let residual = category_total
            .filter(|_| !conflict)
            .map_or(used, |total| used - total);
        let neutral_style = Style::default().fg(palette::TEXT);
        if residual > 0 {
            legend.push(Line::from(vec![
                Span::styled("⛁ ", neutral_style),
                Span::raw(format!(
                    "Unattributed usage: {} tokens (unmeasured)",
                    format_count(residual)
                )),
            ]));
        }
        for index in 0..allocation[5] {
            cells.push(Span::styled(
                if residual as f64 / tokens_per_cell - index as f64 >= 0.7 {
                    "⛁ "
                } else {
                    "⛀ "
                },
                neutral_style,
            ));
        }
        cells.truncate(capacity);
        while cells.len() < capacity {
            cells.push(Span::styled(
                "⛶ ",
                Style::default()
                    .fg(palette::PROMPT_BORDER)
                    .add_modifier(Modifier::DIM),
            ));
        }
        legend.push(Line::from(vec![
            Span::styled(
                "⛶ ",
                Style::default()
                    .fg(palette::PROMPT_BORDER)
                    .add_modifier(Modifier::DIM),
            ),
            Span::raw("Free space: "),
            Span::styled(
                format!(
                    "{} ({:.1}%)",
                    format_count(limit.saturating_sub(used).max(0)),
                    limit.saturating_sub(used).max(0) as f64 * 100.0 / limit as f64
                ),
                Style::default()
                    .fg(palette::INACTIVE)
                    .add_modifier(Modifier::DIM),
            ),
        ]));
        if width < 80 {
            lines.extend(cells.chunks(columns).map(|row| Line::from(row.to_vec())));
            lines.push(Line::default());
            lines.extend(legend);
        } else {
            let legend = crate::transcript_wrap::wrap_lines(
                &legend,
                &crate::transcript_wrap::WrapSpec {
                    wrap_width: width.saturating_sub(columns * 2 + 2).max(1),
                    fill_width: 0,
                    first_prefix: Vec::new(),
                    continuation_prefix: Vec::new(),
                    fill_style: None,
                },
            );
            for index in 0..rows.max(legend.len()) {
                let mut spans = cells
                    .get(index * columns..(index + 1) * columns)
                    .map_or_else(
                        || vec![Span::raw(" ".repeat(columns * 2))],
                        |row| row.to_vec(),
                    );
                spans.push(Span::raw("  "));
                if let Some(entry) = legend.get(index) {
                    spans.extend(entry.spans.clone());
                }
                lines.push(Line::from(spans));
            }
        }
    } else {
        lines.push(usage_line("Context usage unavailable"));
        lines.push(usage_line("Breakdown unavailable"));
    }
    if app.context_expanded {
        lines.push(Line::default());
        lines.push(usage_line("Source details"));
        if app.status.context_refresh_failed && context.is_some() {
            lines.push(usage_line(
                "Attribution stale: refresh failed; retained last successful snapshot",
            ));
        } else if app.status.context_refresh_failed {
            lines.push(usage_line(
                "Attribution refresh failed; no successful snapshot available",
            ));
        }
        if app.status.usage_metrics_refresh_failed && app.status.usage_metrics.is_none() {
            lines.push(usage_line(
                "Session usage refresh failed; no successful metrics available",
            ));
        }
        if let Some(usage) = &app.status.usage {
            lines.push(usage_line(format!(
                "Live source: {}/{}",
                format_count(usage.current_tokens),
                format_count(usage.token_limit)
            )));
        }
        if live.is_none() {
            lines.push(usage_line("Live usage unavailable"));
        }
        if let Some(context) = context {
            lines.push(usage_line(format!(
                "Attribution source: {}/{}",
                format_count(context.total_tokens),
                format_count(context.prompt_token_limit)
            )));
            if let Some(amounts) = context.measured_categories() {
                lines.push(usage_line(format!(
                    "Category source total: {}",
                    format_count(amounts.iter().sum())
                )));
            } else {
                lines.push(usage_line(
                    "Category source total unavailable: incomplete or invalid measurements",
                ));
            }
            lines.push(usage_line(format!(
                "Attribution model: {}",
                sanitize_plain(&context.model_id)
            )));
            if !context.has_valid_total() {
                lines.push(usage_line(
                    "Attribution total or limit invalid; breakdown unavailable",
                ));
            }
            if let Some(usage) = live {
                if context.total_tokens != usage.current_tokens
                    || context.prompt_token_limit != usage.token_limit
                {
                    lines.push(usage_line("Source totals differ; live usage is authoritative. Categories are snapshot values."));
                }
            }
        } else {
            lines.push(usage_line("Attribution source unavailable"));
        }
        lines.push(usage_line(
            "Per-item costs unavailable: tools, agents, memory files, skills, slash commands",
        ));
    }
    lines.push(Line::default());
    lines.push(Line::styled(
        "Session usage",
        Style::default().add_modifier(Modifier::BOLD),
    ));
    if let Some(metrics) = &app.status.usage_metrics {
        if app.status.usage_metrics_refresh_failed {
            lines.push(usage_line("Session usage stale: refresh failed"));
        }
        lines.extend([
            usage_line(format!("Session cost: {}", format_cost(metrics))),
            usage_line(if valid_cost(metrics.total_premium_request_cost) {
                format!(
                    "Premium request cost: {:.2}",
                    metrics.total_premium_request_cost
                )
            } else {
                "Premium request cost: unavailable".into()
            }),
            usage_line(format!("Requests: {}", metrics.total_user_requests)),
            usage_line(format!("API time: {} ms", metrics.total_api_duration_ms)),
        ]);
        if let Some(model) = &metrics.current_model {
            lines.push(usage_line(format!("Model: {}", sanitize_plain(model))));
        }
    }
    if let Some(context) = &app.status.context_attribution {
        lines.push(usage_line(format!("Compactions: {}", context.compactions)));
    }
    crate::transcript_wrap::wrap_lines(
        &lines,
        &crate::transcript_wrap::WrapSpec {
            wrap_width: width.max(1),
            fill_width: 0,
            first_prefix: Vec::new(),
            continuation_prefix: Vec::new(),
            fill_style: None,
        },
    )
}

fn usage_line(text: impl Into<String>) -> Line<'static> {
    Line::from(Span::styled(
        sanitize_plain(&text.into()),
        Style::default()
            .fg(palette::INACTIVE)
            .add_modifier(Modifier::DIM),
    ))
}

fn valid_cost(cost: f64) -> bool {
    cost.is_finite() && cost >= 0.0
}

fn format_cost(metrics: &UsageMetricsSnapshot) -> String {
    match metrics.total_nano_aiu {
        Some(cost) if valid_cost(cost) => format!("{:.3} AIU", cost / 1_000_000_000.0),
        None if valid_cost(metrics.total_premium_request_cost) => {
            format!("{:.1} premium", metrics.total_premium_request_cost)
        }
        _ => "unavailable".into(),
    }
}

fn draw_live_chat(
    frame: &mut Frame,
    app: &App,
    screen: &mut ScreenModel,
    area: Rect,
    platform: Platform,
    animation_elapsed_ms: u64,
) {
    if app.transcript_expanded
        || app.show_internals
        || matches!(app.entries.as_slice(), [ChatEntry::Diagnostic(message)] if message == "new conversation started")
    {
        let lines = chat_lines_at_width_with_clock(app, area.width as usize, animation_elapsed_ms);
        let scroll = lines
            .len()
            .saturating_sub(area.height as usize)
            .min(u16::MAX as usize) as u16;
        frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), area);
        return;
    }

    let spinner_visible = app.spinner_visible();
    let transcript_height = if spinner_visible {
        area.height.saturating_sub(2) as usize
    } else {
        area.height as usize
    };
    let live_assistant_offset = screen.first_visible_assistant_line_offset_at_width_with_clock(
        platform,
        area.width as usize,
        animation_elapsed_ms,
    );
    let mut lines = screen.visible_live_lines_at_width_with_clock(
        platform,
        area.width as usize,
        transcript_height,
        animation_elapsed_ms,
    );
    if spinner_visible {
        if let Some(offset) = live_assistant_offset {
            let assistant_lines = lines.split_off(offset.min(lines.len()));
            lines.extend(spinner_lines_at_width(
                app,
                area.width as usize,
                animation_elapsed_ms,
            ));
            if area.height >= 2 {
                lines.push(Line::default());
            }
            lines.extend(assistant_lines);
        } else {
            if area.height >= 2 {
                lines.push(Line::default());
            }
            lines.extend(spinner_lines_at_width(
                app,
                area.width as usize,
                animation_elapsed_ms,
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_chat(frame: &mut Frame, app: &App, area: Rect, animation_elapsed_ms: u64) {
    let lines = chat_lines_at_width_with_clock(app, area.width as usize, animation_elapsed_ms);
    let scroll = lines
        .len()
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    let paragraph = Paragraph::new(lines).scroll((scroll, 0));
    frame.render_widget(paragraph, area);
}

#[cfg(test)]
fn chat_lines(app: &App) -> Vec<Line<'static>> {
    chat_lines_at_width_with_clock(app, 80, app.animation_elapsed_ms())
}

#[cfg(test)]
fn chat_lines_at_width(app: &App, width: usize) -> Vec<Line<'static>> {
    chat_lines_at_width_with_clock(app, width, app.animation_elapsed_ms())
}

fn chat_lines_at_width_with_clock(
    app: &App,
    width: usize,
    animation_elapsed_ms: u64,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spinner_rendered = false;
    for entry in app.entries() {
        if app.spinner_visible()
            && !spinner_rendered
            && matches!(entry, ChatEntry::Assistant { message_id, .. } if app.assistant_live_ids.contains(message_id))
        {
            lines.extend(spinner_lines_at_width(app, width, animation_elapsed_ms));
            lines.push(Line::default());
            spinner_rendered = true;
        }
        let kind = match entry {
            ChatEntry::User(_) => LiveEntryKind::User,
            ChatEntry::Assistant { agent_id, .. } => {
                if agent_id.is_some() {
                    LiveEntryKind::AssistantNested
                } else {
                    LiveEntryKind::Assistant
                }
            }
            _ => LiveEntryKind::Other,
        };
        let Some(payload) = entry_payload(entry, app.show_internals, app.transcript_expanded)
        else {
            continue;
        };
        lines.extend(render_transcript_payload_with_options(
            kind,
            &payload,
            width,
            crate::screen_model::ToolPlatform::current(),
            animation_elapsed_ms,
            app.transcript_expanded,
        ));
    }
    if app.spinner_visible() && !spinner_rendered {
        lines.push(Line::default());
        lines.extend(spinner_lines_at_width(app, width, animation_elapsed_ms));
    }
    lines
}

fn normalize_spinner_verb(value: &str) -> Option<String> {
    let sanitized = sanitize_plain(value);
    let value = sanitized.trim().trim_end_matches('…').trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn is_in_progress_todo_status(status: &str) -> bool {
    matches!(
        status
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str(),
        "in_progress" | "inprogress" | "active" | "doing"
    )
}

fn builtin_spinner_verb(turn: u64, prompt: &str) -> &'static str {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    turn.hash(&mut hasher);
    prompt.hash(&mut hasher);
    let index = (hasher.finish() as usize) % BUILTIN_SPINNER_VERBS.len();
    BUILTIN_SPINNER_VERBS[index]
}

fn spinner_platform_for(term: Option<&str>, is_macos: bool) -> SpinnerPlatform {
    if term == Some("xterm-ghostty") {
        SpinnerPlatform::Ghostty
    } else if is_macos {
        SpinnerPlatform::Macos
    } else {
        SpinnerPlatform::WindowsLinux
    }
}

fn current_spinner_platform() -> SpinnerPlatform {
    spinner_platform_for(
        std::env::var("TERM").ok().as_deref(),
        cfg!(target_os = "macos"),
    )
}

fn spinner_frames(platform: SpinnerPlatform) -> [&'static str; 12] {
    let base = match platform {
        SpinnerPlatform::Macos => ["·", "✢", "✳", "✶", "✻", "✽"],
        SpinnerPlatform::WindowsLinux => ["·", "✢", "*", "✶", "✻", "✽"],
        SpinnerPlatform::Ghostty => ["·", "✢", "✳", "✶", "✻", "*"],
    };
    let mut frames = [""; 12];
    for (index, frame) in base.iter().enumerate() {
        frames[index] = frame;
    }
    for (index, frame) in base.iter().rev().enumerate() {
        frames[base.len() + index] = frame;
    }
    frames
}

fn spinner_lines_at_width(
    app: &App,
    width: usize,
    animation_elapsed_ms: u64,
) -> Vec<Line<'static>> {
    vec![render_spinner_line(app, width, animation_elapsed_ms)]
}

fn render_spinner_line(app: &App, width: usize, animation_elapsed_ms: u64) -> Line<'static> {
    render_spinner_line_for_platform(app, width, animation_elapsed_ms, current_spinner_platform())
}

fn render_spinner_line_for_platform(
    app: &App,
    width: usize,
    animation_elapsed_ms: u64,
    platform: SpinnerPlatform,
) -> Line<'static> {
    let elapsed_ms = app.spinner_elapsed_ms(animation_elapsed_ms);
    let mode = app.spinner_mode();
    let stall_intensity = spinner_stall_intensity(app, animation_elapsed_ms, mode);
    let flash_opacity = if app.reduced_motion || mode != SpinnerMode::ToolUse {
        0.0
    } else {
        ((elapsed_ms as f64 / 1_000.0 * std::f64::consts::PI).sin() + 1.0) / 2.0
    };
    let message_color = if stall_intensity > 0.0 {
        interpolate_rgb(palette::CLAUDE, SPINNER_ERROR_COLOR, stall_intensity)
    } else if mode == SpinnerMode::ToolUse {
        interpolate_rgb(
            palette::CLAUDE,
            color_components(palette::CLAUDE_SHIMMER),
            flash_opacity,
        )
    } else {
        palette::CLAUDE
    };
    let shimmer_color = if stall_intensity > 0.0 {
        message_color
    } else {
        palette::CLAUDE_SHIMMER
    };
    let glyph = if app.reduced_motion {
        "●"
    } else {
        let frames = spinner_frames(platform);
        frames[((elapsed_ms / SPINNER_FRAME_MS) as usize) % frames.len()]
    };
    let message = &app.spinner.verb;
    let message_width = UnicodeWidthStr::width(message.as_str());
    let prefix_width = 2usize.saturating_add(message_width).saturating_add(1);
    let mut spans = vec![Span::styled(
        format!("{glyph} "),
        Style::default().fg(message_color),
    )];
    spans.extend(spinner_message_spans(
        message,
        message_color,
        shimmer_color,
        mode,
        elapsed_ms,
        stall_intensity,
        app.reduced_motion,
    ));
    let status_parts = spinner_status_parts(app, mode, animation_elapsed_ms, width, prefix_width);
    if !status_parts.is_empty() {
        let status_text = status_parts
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        let thinking_only = status_parts.len() == 1 && status_parts[0].1;
        let style = if thinking_only {
            thinking_status_style(app, elapsed_ms)
        } else {
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(format!(" ({status_text})"), style));
    }
    clip_spinner_line(Line::from(spans), width)
}

fn spinner_message_spans(
    message: &str,
    message_color: Color,
    shimmer_color: Color,
    mode: SpinnerMode,
    elapsed_ms: u64,
    stall_intensity: f64,
    reduced_motion: bool,
) -> Vec<Span<'static>> {
    let base_style = Style::default().fg(message_color);
    if reduced_motion || stall_intensity > 0.0 || mode == SpinnerMode::ToolUse {
        return vec![Span::styled(format!("{message} "), base_style)];
    }

    let message_width = UnicodeWidthStr::width(message);
    let speed_ms = if mode == SpinnerMode::Requesting {
        50
    } else {
        200
    };
    let cycle_length = message_width.saturating_add(20).max(1);
    let cycle_position = (elapsed_ms / speed_ms) as usize % cycle_length;
    let glimmer_index = if mode == SpinnerMode::Requesting {
        cycle_position as isize - 10
    } else {
        message_width as isize + 10 - cycle_position as isize
    };
    let band_start = glimmer_index - 1;
    let band_end = glimmer_index + 2;
    let shimmer_style = Style::default().fg(shimmer_color);
    let mut spans = Vec::new();
    let mut column = 0isize;
    for grapheme in message.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme) as isize;
        let style = if column < band_end && column + grapheme_width > band_start {
            shimmer_style
        } else {
            base_style
        };
        spans.push(Span::styled(grapheme.to_string(), style));
        column += grapheme_width;
    }
    spans.push(Span::styled(" ", base_style));
    spans
}

fn spinner_status_parts(
    app: &App,
    mode: SpinnerMode,
    animation_elapsed_ms: u64,
    width: usize,
    prefix_width: usize,
) -> Vec<(String, bool)> {
    let elapsed_ms = app.spinner_elapsed_ms(animation_elapsed_ms);
    let mut parts = Vec::new();
    if let Some(thinking) = thinking_status(app, animation_elapsed_ms) {
        let with_effort = thinking.0;
        let bare = "thinking".to_string();
        if spinner_status_fits(prefix_width, width, std::slice::from_ref(&with_effort)) {
            parts.push((with_effort, true));
        } else if spinner_status_fits(prefix_width, width, std::slice::from_ref(&bare)) {
            parts.push((bare, true));
        }
    }

    let wants_timer_and_tokens = app.show_internals || elapsed_ms > SPINNER_STATUS_AFTER_MS;
    if wants_timer_and_tokens {
        let timer = format_elapsed(elapsed_ms);
        if spinner_status_fits(
            prefix_width,
            width,
            &parts
                .iter()
                .map(|(text, _)| text.clone())
                .chain(std::iter::once(timer.clone()))
                .collect::<Vec<_>>(),
        ) {
            parts.push((timer, false));
        }
        let tokens = ((app.spinner.displayed_characters + 2) / 4) as u64;
        if tokens > 0 {
            let token_text = format!(
                "{} {} tokens",
                if mode == SpinnerMode::Requesting {
                    "↑"
                } else {
                    "↓"
                },
                format_spinner_tokens(tokens)
            );
            let candidate = parts
                .iter()
                .map(|(text, _)| text.clone())
                .chain(std::iter::once(token_text.clone()))
                .collect::<Vec<_>>();
            if spinner_status_fits(prefix_width, width, &candidate) {
                parts.push((token_text, false));
            }
        }
    }
    parts
}

fn spinner_status_fits(prefix_width: usize, width: usize, parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let status_width = 2usize.saturating_add(UnicodeWidthStr::width(parts.join(" · ").as_str()));
    prefix_width.saturating_add(status_width) <= width
}

fn thinking_status(app: &App, animation_elapsed_ms: u64) -> Option<(String, bool)> {
    if !app.reasoning_live_ids.is_empty() {
        let text = app
            .status
            .reasoning_effort
            .as_deref()
            .filter(|effort| !effort.trim().is_empty())
            .map(|effort| format!("thinking with {} effort", sanitize_plain(effort)))
            .unwrap_or_else(|| "thinking".to_string());
        return Some((text, true));
    }

    let elapsed_ms = app.spinner_elapsed_ms(animation_elapsed_ms);
    let absolute_ms = app.spinner.started_at_ms.saturating_add(elapsed_ms);
    if let Some(thinking_until_ms) = app.spinner.thinking_until_ms {
        if absolute_ms < thinking_until_ms {
            return Some(("thinking".to_string(), true));
        }
        if app
            .spinner
            .thought_until_ms
            .is_some_and(|until| absolute_ms < until)
        {
            let seconds =
                ((app.spinner.thought_duration_ms as f64 / 1_000.0).round() as u64).max(1);
            return Some((format!("thought for {seconds}s"), false));
        }
    }
    None
}

fn thinking_status_style(app: &App, elapsed_ms: u64) -> Style {
    if app.reduced_motion {
        return Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM);
    }
    let opacity = ((elapsed_ms as f64 / 1_000.0 * std::f64::consts::PI).sin() + 1.0) / 2.0;
    Style::default().fg(interpolate_rgb(
        Color::Rgb(
            SPINNER_THINKING_INACTIVE.0,
            SPINNER_THINKING_INACTIVE.1,
            SPINNER_THINKING_INACTIVE.2,
        ),
        (
            SPINNER_THINKING_SHIMMER.0,
            SPINNER_THINKING_SHIMMER.1,
            SPINNER_THINKING_SHIMMER.2,
        ),
        opacity,
    ))
}

fn spinner_stall_intensity(app: &App, animation_elapsed_ms: u64, mode: SpinnerMode) -> f64 {
    if mode == SpinnerMode::ToolUse {
        return 0.0;
    }
    let elapsed_since_output = animation_elapsed_ms.saturating_sub(app.spinner.last_output_at_ms);
    if elapsed_since_output <= SPINNER_STALL_AFTER_MS {
        return 0.0;
    }
    let ramp_elapsed = elapsed_since_output - SPINNER_STALL_AFTER_MS;
    let raw = (ramp_elapsed as f64 / SPINNER_STALL_RAMP_MS as f64).min(1.0);
    if app.reduced_motion {
        return raw;
    }

    let steps = ramp_elapsed / SPINNER_TICK_MS;
    let initial_steps = steps.min(SPINNER_STALL_RAMP_MS / SPINNER_TICK_MS);
    let mut smoothed = 0.0;
    for step in 1..=initial_steps {
        let step_target = (step * SPINNER_TICK_MS) as f64 / SPINNER_STALL_RAMP_MS as f64;
        smoothed += (step_target.min(1.0) - smoothed) * 0.1;
    }
    if steps > initial_steps {
        smoothed = 1.0 - (1.0 - smoothed) * 0.9_f64.powf((steps - initial_steps) as f64);
    }
    smoothed
}

fn format_elapsed(milliseconds: u64) -> String {
    if milliseconds < 60_000 {
        return format!("{}s", milliseconds / 1_000);
    }
    let total_seconds = (milliseconds as f64 / 1_000.0).round() as u64;
    let total_minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    if total_minutes < 60 {
        return format!("{total_minutes}m {seconds}s");
    }
    let total_hours = total_minutes / 60;
    let minutes = total_minutes % 60;
    if total_hours < 24 {
        return format!("{total_hours}h {minutes}m {seconds}s");
    }
    let days = total_hours / 24;
    let hours = total_hours % 24;
    format!("{days}d {hours}h {minutes}m")
}

fn format_spinner_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    if tokens < 1_000_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    }
}

fn color_components(color: Color) -> (u8, u8, u8) {
    match color {
        Color::Rgb(red, green, blue) => (red, green, blue),
        _ => (255, 255, 255),
    }
}

fn interpolate_rgb(start: Color, end: (u8, u8, u8), amount: f64) -> Color {
    let amount = amount.clamp(0.0, 1.0);
    let (start_red, start_green, start_blue) = color_components(start);
    let channel = |from: u8, to: u8| {
        (from as f64 + (to as f64 - from as f64) * amount)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::Rgb(
        channel(start_red, end.0),
        channel(start_green, end.1),
        channel(start_blue, end.2),
    )
}

fn clip_spinner_line(line: Line<'static>, width: usize) -> Line<'static> {
    if width == 0 || line.width() <= width {
        return if width == 0 { Line::default() } else { line };
    }
    let mut remaining = width;
    let mut spans = Vec::new();
    for span in line.spans {
        let mut content = String::new();
        for grapheme in span.content.graphemes(true) {
            let grapheme_width = UnicodeWidthStr::width(grapheme);
            if grapheme_width > remaining {
                break;
            }
            content.push_str(grapheme);
            remaining = remaining.saturating_sub(grapheme_width);
        }
        if !content.is_empty() {
            spans.push(Span::styled(content, span.style));
        }
        if remaining == 0 {
            break;
        }
    }
    Line::from(spans)
}

fn sanitize_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(content) => *content = sanitize_plain(content),
        serde_json::Value::Array(values) => {
            for value in values {
                sanitize_json_value(value);
            }
        }
        serde_json::Value::Object(values) => {
            let sanitized = std::mem::take(values)
                .into_iter()
                .map(|(key, mut value)| {
                    sanitize_json_value(&mut value);
                    (sanitize_plain(&key), value)
                })
                .collect();
            *values = sanitized;
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

fn sanitize_shell_completion(completion: ShellCompletion) -> ShellCompletion {
    ShellCompletion {
        exit: completion.exit.map(|exit| ShellExitMetadata {
            cwd: exit.cwd.map(|value| sanitize_plain(&value)),
            exit_code: exit.exit_code,
            output_file_path: exit.output_file_path.map(|value| sanitize_plain(&value)),
            output_preview: exit.output_preview.map(|value| sanitize_ansi(&value)),
            output_truncated: exit.output_truncated,
            shell_id: sanitize_plain(&exit.shell_id),
        }),
        output: completion.output.map(|value| sanitize_ansi(&value)),
        image_detected: completion.image_detected,
    }
}

fn shell_timeout(arguments: Option<&serde_json::Value>) -> Option<String> {
    let arguments = arguments?.as_object()?;
    ["timeout", "timeout_ms", "timeoutMs"]
        .iter()
        .find_map(|key| arguments.get(*key))
        .and_then(normalize_timeout_value)
}

fn normalize_timeout_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => parse_timeout_ms(value)
            .map(format_timeout)
            .or_else(|| (!value.trim().is_empty()).then(|| value.trim().to_string())),
        serde_json::Value::Number(value) => value.as_u64().map(format_timeout),
        _ => None,
    }
}

fn parse_timeout_ms(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }

    let bytes = value.as_bytes();
    let mut index = 0;
    let mut total = 0u64;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let number_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if number_start == index {
            return None;
        }
        let number = value[number_start..index].parse::<u64>().ok()?;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let (multiplier, unit_length) = if bytes
            .get(index..)
            .is_some_and(|unit| unit.starts_with(b"ms"))
        {
            (1, 2)
        } else if bytes.get(index) == Some(&b's') {
            (1_000, 1)
        } else if bytes.get(index) == Some(&b'm') {
            (60_000, 1)
        } else if bytes.get(index) == Some(&b'h') {
            (3_600_000, 1)
        } else if bytes.get(index) == Some(&b'd') {
            (86_400_000, 1)
        } else if index == bytes.len() {
            (1, 0)
        } else {
            return None;
        };
        total = total.checked_add(number.checked_mul(multiplier)?)?;
        index += unit_length;
    }
    Some(total)
}

fn format_timeout(milliseconds: u64) -> String {
    let total_seconds = milliseconds.saturating_add(999) / 1_000;
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

fn entry_payload(
    entry: &ChatEntry,
    show_internals: bool,
    transcript_expanded: bool,
) -> Option<TranscriptPayload> {
    match entry {
        // Tool-call-only turns and encrypted reasoning arrive without text: draw nothing.
        ChatEntry::Assistant { content, .. } | ChatEntry::Reasoning { content, .. }
            if content.trim().is_empty() =>
        {
            None
        }
        ChatEntry::Assistant { content, .. } => {
            Some(TranscriptPayload::AssistantMarkdown(content.clone()))
        }
        ChatEntry::Reasoning { content, .. } => Some(TranscriptPayload::Reasoning {
            content: content.clone(),
            expanded: transcript_expanded,
        }),
        ChatEntry::Diagnostic(message)
            if show_internals || message == "new conversation started" =>
        {
            Some(TranscriptPayload::Notice {
                kind: NoticeKind::Diagnostic,
                content: message.clone(),
            })
        }
        ChatEntry::Diagnostic(_) => None,
        ChatEntry::Tool {
            tool_call_id,
            tool_name,
            arguments,
            success,
            state,
            agent_id,
            started_at,
            cwd,
            ..
        } => Some(TranscriptPayload::ToolHeader(ToolHeaderPayload {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            arguments: arguments.clone(),
            agent_id: agent_id.clone(),
            started_at: *started_at,
            state: if *success == Some(true) {
                ToolCallState::Success
            } else if *success == Some(false) {
                if matches!(state, ToolCallState::Cancelled) {
                    ToolCallState::Cancelled
                } else {
                    ToolCallState::Error
                }
            } else {
                *state
            },
            cwd: cwd.clone(),
        })),
        ChatEntry::ToolProgress {
            tool_call_id,
            tool_name,
            output,
            status,
            kind,
            agent_id,
            started_at,
            timeout,
        } => Some(TranscriptPayload::ToolProgress(ToolProgressPayload {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            output: output.clone(),
            status: status.clone(),
            kind: *kind,
            agent_id: agent_id.clone(),
            started_at: *started_at,
            timeout: timeout.clone(),
        })),
        ChatEntry::ToolResult {
            tool_call_id,
            tool_name,
            arguments,
            content,
            partial_output,
            shell_completion,
            state,
            agent_id,
            cwd,
        } => Some(TranscriptPayload::ToolResult(ToolResultPayload {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            arguments: arguments.clone(),
            content: content.clone(),
            partial_output: partial_output.clone(),
            shell_completion: shell_completion.clone(),
            state: *state,
            agent_id: agent_id.clone(),
            cwd: cwd.clone(),
        })),
        ChatEntry::AgentLaunch(agents) => {
            Some(TranscriptPayload::AgentLaunch(AgentLaunchPayload {
                agents: agents
                    .iter()
                    .map(|agent| {
                        let metrics = agent.metrics.as_ref();
                        LaunchedAgentPayload {
                            agent: agent.agent.clone(),
                            description: agent.description.clone(),
                            prompt: agent.prompt.clone(),
                            state: agent.state,
                            error: agent.error.clone(),
                            response: agent.response.clone(),
                            duration_ms: metrics.and_then(|metrics| metrics.duration_ms),
                            total_tool_calls: metrics.and_then(|metrics| metrics.total_tool_calls),
                            total_tokens: metrics.and_then(|metrics| metrics.total_tokens),
                        }
                    })
                    .collect(),
                expanded: transcript_expanded,
            }))
        }
        ChatEntry::Subagent {
            name: _,
            tool_call_id,
            description,
            display_name: _,
            status,
            error,
            metrics,
            agent_id,
        } => Some(TranscriptPayload::Subagent(SubagentPayload {
            tool_call_id: tool_call_id.clone(),
            description: description.clone(),
            state: match status {
                SubagentStatus::Running => ToolCallState::Running,
                SubagentStatus::Completed => ToolCallState::Success,
                SubagentStatus::Cancelled => ToolCallState::Cancelled,
                SubagentStatus::Failed => ToolCallState::Error,
            },
            error: error.clone(),
            duration_ms: metrics.as_ref().and_then(|metrics| metrics.duration_ms),
            total_tool_calls: metrics
                .as_ref()
                .and_then(|metrics| metrics.total_tool_calls),
            total_tokens: metrics.as_ref().and_then(|metrics| metrics.total_tokens),
            agent_id: agent_id.clone(),
        })),
        ChatEntry::Banner {
            severity,
            message,
            url,
        } => {
            let content = match url {
                Some(url) => format!("{message} ({url})"),
                None => message.clone(),
            };
            Some(TranscriptPayload::Notice {
                kind: match severity {
                    BannerSeverity::Warning | BannerSeverity::RecoverableError => {
                        NoticeKind::Warning
                    }
                    BannerSeverity::BlockingError => NoticeKind::Error,
                },
                content,
            })
        }
        ChatEntry::Approval {
            category,
            tool_name,
            details,
            status,
        } => {
            let state = match status {
                ApprovalStatus::Pending => "pending",
                ApprovalStatus::ApprovedOnce => "allowed once",
                ApprovalStatus::Denied => "denied",
                ApprovalStatus::Trusted => "trusted",
            };
            Some(TranscriptPayload::Notice {
                kind: NoticeKind::Approval,
                content: format!("{} ({tool_name}) {state}: {details}", category),
            })
        }
        _ => {
            let lines = entry_lines(entry, show_internals, transcript_expanded);
            (!lines.is_empty()).then_some(TranscriptPayload::PreRendered(lines))
        }
    }
}

fn approval_entry(request: &ApprovalRequest, status: ApprovalStatus) -> ChatEntry {
    ChatEntry::Approval {
        category: sanitize_plain(request.category.label()),
        tool_name: sanitize_plain(&request.tool_name),
        details: sanitize_plain(&request.details),
        status,
    }
}

fn entry_lines(
    entry: &ChatEntry,
    _show_internals: bool,
    _transcript_expanded: bool,
) -> Vec<Line<'static>> {
    match entry {
        ChatEntry::User(content) => {
            let content = truncate_user_content(content);
            markdown_lines(&content, Style::default().fg(palette::TEXT))
        }
        ChatEntry::Assistant { content, .. } => {
            assistant_markdown_lines(content, Style::default().fg(palette::TEXT))
        }
        ChatEntry::Diagnostic(_)
        | ChatEntry::Reasoning { .. }
        | ChatEntry::Subagent { .. }
        | ChatEntry::AgentLaunch(_)
        | ChatEntry::Banner { .. }
        | ChatEntry::Approval { .. }
        | ChatEntry::Tool { .. }
        | ChatEntry::ToolProgress { .. }
        | ChatEntry::ToolResult { .. } => Vec::new(),
        ChatEntry::LocalOutput(lines) => local_output_lines(lines),
        ChatEntry::Completed(summary) => summary
            .iter()
            .map(|summary| {
                Line::from(Span::styled(
                    format!("✻ {summary}"),
                    Style::default().fg(palette::INACTIVE),
                ))
            })
            .collect(),
    }
}

const TURN_SUMMARY_VERBS: [&str; 8] = [
    "Baked",
    "Brewed",
    "Churned",
    "Cogitated",
    "Cooked",
    "Crunched",
    "Sautéed",
    "Worked",
];

fn format_turn_duration(elapsed_ms: u64) -> String {
    let seconds = elapsed_ms / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

fn local_output_lines(lines: &[Line<'static>]) -> Vec<Line<'static>> {
    let lines = if lines.is_empty() {
        vec![Line::from(Span::styled(
            "(no content)",
            Style::default()
                .fg(palette::INACTIVE)
                .add_modifier(Modifier::DIM),
        ))]
    } else {
        lines.to_vec()
    };
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let gutter = if index == 0 { "  ⎿  " } else { "     " };
            let gutter_style = if index == 0 {
                Style::default()
                    .fg(palette::INACTIVE)
                    .add_modifier(Modifier::DIM)
            } else {
                Style::default()
            };
            let mut spans = vec![Span::styled(gutter, gutter_style)];
            spans.extend(line.spans.clone());
            Line::from(spans)
        })
        .collect()
}

fn markdown_lines(content: &str, base_style: Style) -> Vec<Line<'static>> {
    let mut renderer = MarkdownRenderer::new(base_style);
    let parser = Parser::new_ext(
        content,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES,
    );
    for event in parser {
        renderer.push(event);
    }
    renderer.finish()
}

fn truncate_user_content(content: &str) -> String {
    const MAX_GRAPHEMES: usize = 10_000;
    const EDGE_GRAPHEMES: usize = 2_500;

    let graphemes = content.graphemes(true).collect::<Vec<_>>();
    if graphemes.len() <= MAX_GRAPHEMES {
        return content.to_string();
    }

    let first_end = graphemes
        .iter()
        .take(EDGE_GRAPHEMES)
        .map(|grapheme| grapheme.len())
        .sum::<usize>();
    let last_start = content.len()
        - graphemes
            .iter()
            .rev()
            .take(EDGE_GRAPHEMES)
            .map(|grapheme| grapheme.len())
            .sum::<usize>();
    let omitted_newlines = content[first_end..last_start]
        .chars()
        .filter(|character| *character == '\n')
        .count();

    format!(
        "{}\n… +{omitted_newlines} lines …\n{}",
        &content[..first_end],
        &content[last_start..]
    )
}

struct MarkdownRenderer {
    lines: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    styles: Vec<Style>,
    muted: bool,
    list_depth: usize,
    code_block: bool,
    table: Option<MarkdownTable>,
}

struct MarkdownTable {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_cell: String,
    header_rows: usize,
}

impl MarkdownRenderer {
    fn new(base_style: Style) -> Self {
        Self {
            lines: Vec::new(),
            spans: Vec::new(),
            muted: base_style.fg == Some(Color::DarkGray),
            styles: vec![base_style],
            list_depth: 0,
            code_block: false,
            table: None,
        }
    }

    fn push(&mut self, event: MarkdownEvent<'_>) {
        match event {
            MarkdownEvent::Start(tag) => self.start(tag),
            MarkdownEvent::End(tag) => self.end(tag),
            MarkdownEvent::Text(text) => self.push_text(&text),
            MarkdownEvent::Code(code) if self.table.is_some() => {
                self.push_table_text(&code);
            }
            MarkdownEvent::Code(code) => self.spans.push(Span::styled(
                code.into_string(),
                self.accent(Color::Rgb(242, 204, 96)),
            )),
            MarkdownEvent::SoftBreak if self.table.is_some() => self.push_table_text(" "),
            MarkdownEvent::SoftBreak => self.spans.push(Span::raw(" ")),
            MarkdownEvent::HardBreak => self.flush_line(),
            MarkdownEvent::Rule => {
                self.flush_line();
                self.spans.push(Span::styled(
                    "----------------------------------------",
                    self.accent(Color::DarkGray),
                ));
                self.flush_line();
            }
            MarkdownEvent::TaskListMarker(checked) => self.spans.push(Span::styled(
                if checked { "[x] " } else { "[ ] " },
                self.accent(Color::Rgb(240, 177, 94)),
            )),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Table(alignments) => {
                self.flush_line();
                self.table = Some(MarkdownTable {
                    alignments,
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    current_cell: String::new(),
                    header_rows: 0,
                });
            }
            Tag::TableHead | Tag::TableRow | Tag::TableCell => {}
            Tag::Paragraph => {}
            Tag::Heading { .. } => self.push_style(
                self.accent(Color::Rgb(139, 181, 255))
                    .add_modifier(Modifier::BOLD),
            ),
            Tag::Strong => self.push_style(self.style().add_modifier(Modifier::BOLD)),
            Tag::Emphasis => self.push_style(self.style().add_modifier(Modifier::ITALIC)),
            Tag::Strikethrough => self.push_style(self.style().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { .. } => self.push_style(
                self.accent(Color::Rgb(139, 181, 255))
                    .add_modifier(Modifier::UNDERLINED),
            ),
            Tag::BlockQuote(_) => self
                .spans
                .push(Span::styled("> ", self.accent(Color::Rgb(132, 147, 160)))),
            Tag::List(_) => self.list_depth += 1,
            Tag::Item => self.spans.push(Span::styled(
                format!("{}* ", "  ".repeat(self.list_depth.saturating_sub(1))),
                self.accent(Color::Rgb(240, 177, 94)),
            )),
            Tag::CodeBlock(_) => {
                self.flush_line();
                self.code_block = true;
                self.push_style(self.accent(Color::Rgb(180, 190, 200)));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table
                        .current_row
                        .push(std::mem::take(&mut table.current_cell));
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(std::mem::take(&mut table.current_row));
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    if !table.current_row.is_empty() {
                        table.rows.push(std::mem::take(&mut table.current_row));
                    }
                    table.header_rows = table.rows.len();
                }
            }
            TagEnd::Table => self.render_table(),
            TagEnd::Paragraph | TagEnd::Item | TagEnd::BlockQuote(_) => self.flush_line(),
            TagEnd::Heading(_) => {
                self.flush_line();
                self.pop_style();
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link => {
                self.pop_style()
            }
            TagEnd::List(_) => self.list_depth = self.list_depth.saturating_sub(1),
            TagEnd::CodeBlock => {
                self.flush_line();
                self.code_block = false;
                self.pop_style();
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.table.is_some() {
            self.push_table_text(text);
        } else if self.code_block {
            for (index, line) in text.split('\n').enumerate() {
                if index > 0 {
                    self.flush_line();
                }
                if !line.is_empty() {
                    self.spans
                        .push(Span::styled(format!("  {line}"), self.style()));
                }
            }
        } else {
            self.spans
                .push(Span::styled(text.to_string(), self.style()));
        }
    }

    fn push_table_text(&mut self, text: &str) {
        if let Some(table) = &mut self.table {
            table.current_cell.push_str(text);
        }
    }

    fn render_table(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        let column_count = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        let widths: Vec<usize> = (0..column_count)
            .map(|column| {
                table
                    .rows
                    .iter()
                    .filter_map(|row| row.get(column))
                    .map(|cell| cell.chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();

        for (row_index, row) in table.rows.iter().enumerate() {
            if row_index == table.header_rows {
                let divider = widths
                    .iter()
                    .map(|width| "-".repeat(width + 1))
                    .collect::<Vec<_>>()
                    .join("+");
                self.lines.push(Line::from(Span::styled(
                    divider,
                    self.accent(Color::DarkGray),
                )));
            }
            let cells = (0..column_count)
                .map(|column| {
                    let cell = row.get(column).map(String::as_str).unwrap_or("");
                    match table
                        .alignments
                        .get(column)
                        .copied()
                        .unwrap_or(Alignment::None)
                    {
                        Alignment::Right => format!("{cell:>width$}", width = widths[column]),
                        Alignment::Center => {
                            let padding = widths[column].saturating_sub(cell.chars().count());
                            let left = padding / 2;
                            format!("{}{cell}{}", " ".repeat(left), " ".repeat(padding - left))
                        }
                        Alignment::None | Alignment::Left => {
                            format!("{cell:<width$}", width = widths[column])
                        }
                    }
                })
                .collect::<Vec<_>>()
                .join(" | ");
            let style = if row_index < table.header_rows {
                self.style().add_modifier(Modifier::BOLD)
            } else {
                self.style()
            };
            self.lines.push(Line::from(Span::styled(cells, style)));
        }
    }

    fn style(&self) -> Style {
        *self.styles.last().expect("base Markdown style is present")
    }

    fn accent(&self, color: Color) -> Style {
        if self.muted {
            self.style()
        } else {
            self.style().fg(color)
        }
    }

    fn push_style(&mut self, style: Style) {
        self.styles.push(style);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn flush_line(&mut self) {
        if !self.spans.is_empty() {
            self.lines.push(Line::from(std::mem::take(&mut self.spans)));
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_line();
        self.lines
    }
}

fn format_count(value: i64) -> String {
    let digits = value.to_string();
    let mut result = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(character);
    }
    result
}

#[cfg(test)]
#[path = "tui_rendering_fixtures.rs"]
mod rendering_fixtures;

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::time::Duration;

    use copilot_sdk::rpc::{AgentInfo, FleetStartResult};
    use copilot_sdk::types::{ContextTier, Model, SessionId, SessionMetadata};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::Line;
    use ratatui::Terminal;
    use serde_json::json;
    use unicode_segmentation::UnicodeSegmentation;

    use super::{
        builtin_spinner_verb, chat_lines_at_width_with_clock, clear_visible_viewport,
        consume_terminal_event, displayed_reasoning_effort, draw, draw_live_chat, format_elapsed,
        format_spinner_tokens, handle_key, model_context_label, model_cost_label_for,
        model_picker_row_for, picker_item_count, render_spinner_line_for_platform,
        run_loop_for_test, run_terminal_startup, send_with_fleet_fallback,
        skill_selection_for_invocation, spinner_frames, spinner_message_spans,
        spinner_platform_for, spinner_stall_intensity, thinking_status, App, ChatEntry,
        ModelSelection, RunLoopSchedule, SendPath, SpinnerMode, SpinnerPlatform,
        TerminalCapabilities, TerminalStartupOperationAdapter, UiAction, MAX_PICKER_ROWS,
        SPINNER_STATUS_AFTER_MS, STARTUP_ART_ROWS,
    };
    use crate::events::{
        ContextAttributionSnapshot, ContextCategorySnapshot, EventUpdate, TodoDependencySnapshot,
        TodoRowSnapshot, TodoSnapshot, UsageMetricsSnapshot, UsageSnapshot,
    };
    use crate::palette;
    use crate::permissions::{ApprovalCategory, ApprovalDecision, ApprovalRequest};
    use crate::screen_model::{
        render_entry_lines, render_transcript_payload, render_transcript_payload_with_clock,
        terminal_options, LiveEntryKind, ScreenChange, ScreenModel, ToolCallState,
        ToolHeaderPayload, ToolPlatform, TranscriptPayload,
    };
    use crate::skills::{Skill, SkillCatalog, SkillRoot, SkillRootSource, SkillSelection};
    use crate::toolset::{Toolset, CANONICAL_TOOLS, TOOL_COUNT};

    /// Windows gives the main thread 1 MiB; in a debug build the frames that enclose
    /// `process_terminal_events` (`main`, tokio `block_on`, `run`, `run_loop`) take about 288 KiB.
    const CTRL_N_STACK_BUDGET: usize = (1024 - 288) * 1024;

    #[test]
    fn idle_ctrl_n_replaces_the_session_within_the_main_thread_stack_budget() {
        const CHILD: &str = "PICOPILOT_CTRL_N_STACK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // A stack overflow aborts the whole process, so the scenario runs in a child.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tui::tests::idle_ctrl_n_replaces_the_session_within_the_main_thread_stack_budget",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "Ctrl+N child exited with {:?}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "Ctrl+N child did not run the regression test: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        std::thread::Builder::new()
            .stack_size(CTRL_N_STACK_BUDGET)
            .spawn(|| {
                let executor = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                executor.block_on(async {
                    let (mut runtime, server) = tokio::spawn(crate::runtime::offline::runtime())
                        .await
                        .unwrap();
                    let mut events = runtime.session.subscribe();
                    for context_command in [None, Some("/context"), Some("/context all")] {
                        let previous_session = runtime.session.id().to_string();
                        let mut app = App::new(Some("gpt-5".to_string()));
                        app.set_session_id(previous_session.clone());
                        app.set_reasoning_effort(Some("high".to_string()));
                        app.set_toolset(Toolset::shell_only());
                        app.add_local_output("previous conversation");
                        let mut screen = ScreenModel::default();
                        let mut terminal =
                            Terminal::with_options(TestBackend::new(100, 22), terminal_options())
                                .unwrap();
                        apply_pending_changes(&mut app, &mut screen, &mut terminal);
                        if let Some(command) = context_command {
                            for character in command.chars() {
                                handle_key(
                                    &mut app,
                                    key(KeyCode::Char(character), KeyEventKind::Press),
                                );
                            }
                            assert_eq!(
                                handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
                                UiAction::LoadUsageCommand
                            );
                            terminal
                                .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
                                .unwrap();
                            assert!(terminal_rows(&terminal)
                                .join("\n")
                                .contains("Context Usage"));
                        }
                        app.push_input('x');

                        // Without a console the ambient-input drain after Ctrl+N may fail;
                        // the reset itself is asserted from the resulting state.
                        let _ = super::process_terminal_events(
                            &mut app,
                            Some(&mut runtime),
                            Some(&mut events),
                            Some(Event::Key(KeyEvent::new(
                                KeyCode::Char('n'),
                                KeyModifiers::CONTROL,
                            ))),
                        )
                        .await;

                        let new_session = runtime.session.id().to_string();
                        assert_ne!(new_session, previous_session);
                        assert_eq!(app.session_id.as_deref(), Some(new_session.as_str()));
                        assert_eq!(
                            app.entries(),
                            &[ChatEntry::Diagnostic(
                                "new conversation started".to_string()
                            )]
                        );
                        assert_eq!(app.status().model.as_deref(), Some("gpt-5"));
                        assert_eq!(app.status().reasoning_effort.as_deref(), Some("high"));
                        assert_eq!(app.toolset(), Toolset::shell_only());
                        assert!(app.input().is_empty());
                        apply_pending_changes(&mut app, &mut screen, &mut terminal);
                        terminal
                            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
                            .unwrap();
                        let visible = terminal_rows(&terminal).join("\n");
                        assert!(
                            visible.contains("new conversation started"),
                            "missing visible confirmation after {context_command:?}: {visible}"
                        );
                        assert!(!visible.contains("previous conversation"));
                        assert!(!visible.contains("Context Usage"));
                    }
                    server.abort();
                });
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn test_skill_catalog() -> SkillCatalog {
        let root = SkillRoot {
            path: PathBuf::from("C:\\project\\.agents\\skills"),
            source: SkillRootSource::Project,
        };
        SkillCatalog::from_parts(
            vec![root.clone()],
            vec![
                Skill {
                    name: "rust-review".to_string(),
                    description: "Review Rust code".to_string(),
                    user_invocable: true,
                    directory: root.path.join("rust-review"),
                    root: root.clone(),
                },
                Skill {
                    name: "runbook-extended".to_string(),
                    description: "Follow an extended incident runbook".to_string(),
                    user_invocable: true,
                    directory: root.path.join("runbook-extended"),
                    root: root.clone(),
                },
                Skill {
                    name: "runbook".to_string(),
                    description: "Follow an incident runbook".to_string(),
                    user_invocable: true,
                    directory: root.path.join("runbook"),
                    root: root.clone(),
                },
                Skill {
                    name: "internal-helper".to_string(),
                    description: "Internal-only helper".to_string(),
                    user_invocable: false,
                    directory: root.path.join("internal-helper"),
                    root,
                },
            ],
            Vec::new(),
        )
    }

    fn long_skill_catalog(count: usize) -> SkillCatalog {
        let root = SkillRoot {
            path: PathBuf::from("C:\\project\\.agents\\skills"),
            source: SkillRootSource::Project,
        };
        let skills = (0..count)
            .map(|index| Skill {
                name: format!("skill-{index}"),
                description: format!("Description {index}"),
                user_invocable: true,
                directory: root.path.join(format!("skill-{index}")),
                root: root.clone(),
            })
            .collect();
        SkillCatalog::from_parts(vec![root], skills, Vec::new())
    }

    fn rendered_rows(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("surface should render");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn post_startup_app(model: Option<String>) -> App {
        let mut app = App::new(model);
        app.dismiss_startup_surface();
        app
    }

    fn terminal_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn apply_pending_changes(
        app: &mut App,
        screen: &mut ScreenModel,
        terminal: &mut Terminal<TestBackend>,
    ) {
        for change in app.take_screen_changes() {
            screen
                .apply_change(terminal, change)
                .expect("screen change should apply");
        }
    }

    fn test_sessions(count: usize) -> Vec<SessionMetadata> {
        (0..count)
            .map(|index| SessionMetadata {
                session_id: SessionId::from(format!("session-{index}")),
                start_time: "2026-08-31T12:00:00Z".to_string(),
                modified_time: format!("2026-08-31T12:{index:02}:00Z"),
                summary: Some(format!("session-{index}")),
                is_remote: false,
                client_name: None,
                last_client_name: None,
            })
            .collect()
    }

    #[derive(Default)]
    struct StartupRecorder {
        operations: Vec<&'static str>,
        reset_should_fail: bool,
    }

    impl TerminalStartupOperationAdapter for StartupRecorder {
        fn initialize(&mut self) -> io::Result<()> {
            self.operations.push("initialize");
            Ok(())
        }

        fn reset_visible_viewport(&mut self) -> io::Result<()> {
            self.operations.push("reset_visible_viewport");
            if self.reset_should_fail {
                return Err(io::Error::other("reset failed"));
            }
            Ok(())
        }

        fn first_draw(&mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + '_>> {
            self.operations.push("first_draw");
            Box::pin(async { Ok(()) })
        }

        fn restore(&mut self) -> io::Result<()> {
            self.operations.push("restore");
            Ok(())
        }
    }

    #[tokio::test]
    async fn interactive_startup_resets_before_the_first_draw_and_restores() {
        let mut startup = StartupRecorder::default();

        run_terminal_startup(
            &mut startup,
            TerminalCapabilities {
                stdin_is_terminal: true,
                stdout_is_terminal: true,
            },
        )
        .await
        .expect("interactive startup should complete");

        assert_eq!(
            startup.operations,
            [
                "initialize",
                "reset_visible_viewport",
                "first_draw",
                "restore"
            ]
        );
    }
    #[tokio::test]
    async fn redirected_startup_skips_all_operations() {
        for capabilities in [
            TerminalCapabilities {
                stdin_is_terminal: false,
                stdout_is_terminal: true,
            },
            TerminalCapabilities {
                stdin_is_terminal: true,
                stdout_is_terminal: false,
            },
            TerminalCapabilities {
                stdin_is_terminal: false,
                stdout_is_terminal: false,
            },
        ] {
            let mut startup = StartupRecorder::default();

            run_terminal_startup(&mut startup, capabilities)
                .await
                .expect("redirected startup should be a no-op");

            assert!(startup.operations.is_empty());
        }
    }
    #[tokio::test]
    async fn reset_failure_does_not_skip_first_draw_or_restore() {
        let mut startup = StartupRecorder {
            reset_should_fail: true,
            ..StartupRecorder::default()
        };

        run_terminal_startup(
            &mut startup,
            TerminalCapabilities {
                stdin_is_terminal: true,
                stdout_is_terminal: true,
            },
        )
        .await
        .expect("reset failure should not fail startup");

        assert_eq!(
            startup.operations,
            [
                "initialize",
                "reset_visible_viewport",
                "first_draw",
                "restore"
            ]
        );
    }

    #[tokio::test]
    async fn ctrl_c_exits_the_event_loop_and_cleans_the_startup_backend_without_transcript_commits()
    {
        let mut app = App::new(None);
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("startup frame should draw");
        assert!(terminal_rows(&terminal)
            .iter()
            .any(|row| row.contains("Picopilot")));

        let screen = ScreenModel::default();
        run_loop_for_test(&mut terminal, &mut app, Event::Key(ctrl_key('c')))
            .await
            .expect("Ctrl-C should exit the loop cleanly");

        assert!(app.should_quit());
        assert!(terminal_rows(&terminal)
            .iter()
            .all(|row| row == &" ".repeat(80)));
        assert!(app.entries().is_empty());
        assert!(app.take_screen_changes().is_empty());
        assert_eq!(screen.committed_count(), 0);
        assert!(screen.live_entries().is_empty());
    }

    #[test]
    fn visible_viewport_reset_clears_only_the_current_screen() {
        let mut output = Vec::new();

        clear_visible_viewport(&mut output).expect("visible reset should write");

        assert_eq!(output, b"\x1b[2J\x1b[1;1H\n");
        assert_eq!(output.iter().filter(|&&byte| byte == b'\n').count(), 1);
        assert!(!output.windows(4).any(|bytes| bytes == b"\x1b[3J"));
        assert!(!output.windows(6).any(|bytes| bytes == b"\x1b[?1049h"));
        assert!(!output.windows(6).any(|bytes| bytes == b"\x1b[?1049l"));
    }

    #[test]
    fn accumulates_streamed_assistant_deltas_into_one_entry() {
        let mut app = App::new(Some("gpt-5".to_string()));

        app.apply(EventUpdate::AssistantDelta {
            message_id: "message-1".to_string(),
            content: "The patch".to_string(),
            agent_id: None,
        });
        app.apply(EventUpdate::AssistantDelta {
            message_id: "message-1".to_string(),
            content: " is ready.".to_string(),
            agent_id: None,
        });

        assert_eq!(
            app.entries(),
            &[ChatEntry::Assistant {
                message_id: "message-1".to_string(),
                content: "The patch is ready.".to_string(),
                agent_id: None,
            }]
        );
    }

    #[test]
    fn reasoning_is_collapsed_by_default_and_expands_from_the_canonical_entry() {
        let mut app = post_startup_app(None);
        app.apply(EventUpdate::Reasoning {
            reasoning_id: "reasoning-render".to_string(),
            content: "private\u{1b}[31m reasoning".to_string(),
            agent_id: Some("agent-secret".to_string()),
        });

        let collapsed = rendered_rows(&app, 80, 12);
        assert!(collapsed.iter().any(|row| row.contains("✻ Thinking…")));
        assert!(!collapsed.iter().any(|row| row.contains("private")));
        assert!(!collapsed.iter().any(|row| row.contains("agent-secret")));

        assert_eq!(handle_key(&mut app, ctrl_key('o')), UiAction::None);
        let expanded = rendered_rows(&app, 80, 12);
        assert!(expanded.iter().any(|row| row.contains("private reasoning")));
        assert!(!expanded.iter().any(|row| row.contains("Thinking…")));
        assert!(!expanded.iter().any(|row| row.contains("agent-secret")));
    }

    #[test]
    fn committed_transcript_expands_in_the_mutable_view_without_new_commits() {
        let mut app = post_startup_app(None);
        app.apply(EventUpdate::Reasoning {
            reasoning_id: "reasoning-committed".to_string(),
            content: "full reasoning body".to_string(),
            agent_id: None,
        });
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-committed".to_string(),
            tool_name: "custom_tool".to_string(),
            arguments: None,
            agent_id: None,
        });
        app.apply(EventUpdate::ToolCompleted {
            tool_call_id: "tool-committed".to_string(),
            success: false,
            message: Some("InputValidationError: full committed tool result".to_string()),
            shell_completion: None,
            agent_id: None,
        });

        let mut screen = ScreenModel::default();
        let mut terminal = Terminal::with_options(TestBackend::new(100, 24), terminal_options())
            .expect("inline terminal should initialize");
        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        let committed_count = screen.committed_count();
        let committed_ids = screen
            .committed_entries()
            .iter()
            .map(|entry| entry.id().to_string())
            .collect::<Vec<_>>();
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .expect("compact transcript should render");
        let compact = terminal_rows(&terminal);
        assert!(compact
            .iter()
            .any(|row| row.contains("Invalid tool parameters")));
        assert!(!compact
            .iter()
            .any(|row| row.contains("full committed tool result")));

        assert_eq!(handle_key(&mut app, ctrl_key('o')), UiAction::None);
        screen.set_verbose(app.transcript_expanded());
        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .expect("expanded transcript should render");
        let expanded = terminal_rows(&terminal);
        assert!(expanded
            .iter()
            .any(|row| row.contains("full reasoning body")));
        assert!(expanded
            .iter()
            .any(|row| row.contains("full committed tool result")));
        assert_eq!(screen.committed_count(), committed_count);
        assert_eq!(
            screen
                .committed_entries()
                .iter()
                .map(|entry| entry.id())
                .collect::<Vec<_>>(),
            committed_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press)),
            UiAction::None
        );
        screen.set_verbose(app.transcript_expanded());
        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .expect("compact transcript should return");
        assert!(!app.transcript_expanded());
        let compact_again = chat_lines_at_width_with_clock(&app, 100, 0);
        assert!(compact_again
            .iter()
            .any(|line| line.to_string().contains("Thinking…")));
        assert!(!compact_again
            .iter()
            .any(|line| line.to_string().contains("full reasoning body")));
    }

    #[test]
    fn collapsed_reasoning_styles_text_dim_italic_and_glyph_subtle() {
        let lines = render_transcript_payload(
            LiveEntryKind::Other,
            &TranscriptPayload::Reasoning {
                content: "private reasoning".to_string(),
                expanded: false,
            },
            80,
        );
        let spans = &lines[1].spans;
        assert_eq!(spans[0].style.fg, Some(palette::SUBTLE));
        assert_eq!(spans[1].content, "Thinking…");
        assert!(spans[1].style.add_modifier.contains(Modifier::DIM));
        assert!(spans[1].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn diagnostics_toggle_in_the_mutable_view_without_committing_or_duplicating() {
        let mut app = post_startup_app(None);
        app.add_diagnostic("internal diagnostic detail");
        let mut screen = ScreenModel::default();
        let mut terminal = Terminal::with_options(TestBackend::new(100, 24), terminal_options())
            .expect("inline terminal should initialize");

        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        assert_eq!(screen.committed_count(), 0);
        assert_eq!(app.entries().len(), 1);

        assert_eq!(handle_key(&mut app, ctrl_key('i')), UiAction::None);
        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .expect("diagnostic view should render");
        let visible = terminal_rows(&terminal);
        assert!(visible
            .iter()
            .any(|row| row.contains("internal diagnostic detail")));
        assert_eq!(screen.committed_count(), 0);
        assert_eq!(app.entries().len(), 1);

        assert_eq!(handle_key(&mut app, ctrl_key('i')), UiAction::None);
        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        assert!(!app.show_internals);
        assert_eq!(screen.committed_count(), 0);
        assert_eq!(app.entries().len(), 1);
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .expect("diagnostic view should hide again");
        assert!(!terminal_rows(&terminal)
            .iter()
            .any(|row| row.contains("internal diagnostic detail")));
    }

    #[test]
    fn subagents_render_as_task_calls_with_metrics_and_without_identity_prefixes() {
        let mut app = post_startup_app(None);
        app.apply(EventUpdate::SubagentStarted {
            name: "explore".to_string(),
            description: "Inspect the repository".to_string(),
            display_name: "Explore".to_string(),
            tool_call_id: "task-1".to_string(),
            agent_id: Some("agent-secret".to_string()),
        });
        let running = rendered_rows(&app, 100, 14);
        assert!(running
            .iter()
            .any(|row| row.contains("Agent(Inspect the repository)")));
        assert!(!running.iter().any(|row| row.contains("Explore")));
        assert!(!running.iter().any(|row| row.contains("agent-secret")));

        app.apply(EventUpdate::SubagentCompleted {
            name: "explore".to_string(),
            tool_call_id: "task-1".to_string(),
            cancelled: false,
            duration_ms: Some(1_200),
            total_tool_calls: Some(3),
            total_tokens: Some(450),
            agent_id: Some("agent-secret".to_string()),
        });
        let completed = rendered_rows(&app, 100, 14);
        assert!(completed
            .iter()
            .any(|row| row.contains("Done (3 tool uses · 450 tokens · 1s)")));
    }

    #[test]
    fn task_calls_render_as_claude_agent_calls_and_hide_subagent_internals() {
        fn rows_contain_exact(text: &str, row: &str) -> bool {
            text.lines().any(|line| line.trim() == row)
        }
        let mut app = post_startup_app(None);
        for (id, description, prompt) in [
            ("task-1", "Check release notes", "Verify the release notes"),
            ("task-2", "Ping", "reply with exactly: pong"),
        ] {
            app.apply(EventUpdate::ToolStarted {
                tool_call_id: id.to_string(),
                tool_name: "task".to_string(),
                arguments: Some(json!({
                    "agent_type": "general-purpose",
                    "description": description,
                    "prompt": prompt,
                })),
                agent_id: None,
            });
        }
        app.apply(EventUpdate::SubagentStarted {
            name: "qa".to_string(),
            description: "Ping".to_string(),
            display_name: "QA".to_string(),
            tool_call_id: "task-2".to_string(),
            agent_id: Some("qa-agent".to_string()),
        });
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "inner".to_string(),
            tool_name: "bash".to_string(),
            arguments: Some(json!({"command": "echo pong"})),
            agent_id: Some("qa-agent".to_string()),
        });

        let text = rendered_rows(&app, 100, 14).join("\n");
        assert!(
            rows_contain_exact(&text, "● Agent(Check release notes)"),
            "{text}"
        );
        assert!(rows_contain_exact(&text, "● Agent(Ping)"), "{text}");
        assert!(text.contains("Running…"), "{text}");
        assert!(!text.contains("Bash("), "{text}");
        assert!(!text.contains("reply with exactly"), "{text}");

        app.apply(EventUpdate::ToolCompleted {
            tool_call_id: "task-1".to_string(),
            success: false,
            message: Some("agent unavailable".to_string()),
            agent_id: None,
            shell_completion: None,
        });
        app.apply(EventUpdate::SubagentCompleted {
            name: "qa".to_string(),
            tool_call_id: "task-2".to_string(),
            cancelled: false,
            duration_ms: Some(3_200),
            total_tool_calls: Some(2),
            total_tokens: Some(1_520),
            agent_id: Some("qa-agent".to_string()),
        });
        app.apply(EventUpdate::ToolCompleted {
            tool_call_id: "task-2".to_string(),
            success: true,
            message: Some("pong\nline two".to_string()),
            agent_id: None,
            shell_completion: None,
        });
        app.apply(EventUpdate::AssistantMessage {
            message_id: "subagent-message".to_string(),
            content: "pong\nline two".to_string(),
            agent_id: Some("qa-agent".to_string()),
        });
        let text = rendered_rows(&app, 100, 20).join("\n");
        assert!(text.contains("Failed: agent unavailable"), "{text}");
        assert!(
            text.contains("Done (2 tool uses · 1.5k tokens · 3s)"),
            "{text}"
        );
        assert!(!text.contains("Running…"), "{text}");
        assert!(!text.contains("line two"), "{text}");

        app.transcript_expanded = true;
        app.queue_all_screen_changes();
        let text = rendered_rows(&app, 100, 24).join("\n");
        assert_eq!(text.matches("line two").count(), 1, "{text}");
    }

    #[test]
    fn subagent_terminal_states_use_neutral_summaries_and_omit_missing_metrics() {
        let mut app = post_startup_app(None);
        app.apply(EventUpdate::SubagentStarted {
            name: "failed-task".to_string(),
            description: "Fail the task".to_string(),
            display_name: "Explore".to_string(),
            tool_call_id: "task-failed".to_string(),
            agent_id: None,
        });
        app.apply(EventUpdate::SubagentFailed {
            name: "failed-task".to_string(),
            tool_call_id: "task-failed".to_string(),
            error: "permission denied".to_string(),
            duration_ms: None,
            total_tool_calls: Some(1),
            total_tokens: None,
            agent_id: None,
        });
        app.apply(EventUpdate::SubagentStarted {
            name: "cancelled-task".to_string(),
            description: "Cancel the task".to_string(),
            display_name: "Explore".to_string(),
            tool_call_id: "task-cancelled".to_string(),
            agent_id: None,
        });
        app.apply(EventUpdate::SubagentCompleted {
            name: "cancelled-task".to_string(),
            tool_call_id: "task-cancelled".to_string(),
            cancelled: true,
            duration_ms: None,
            total_tool_calls: None,
            total_tokens: None,
            agent_id: None,
        });

        let rows = rendered_rows(&app, 100, 16);
        assert!(rows
            .iter()
            .any(|row| row.contains("Failed: permission denied")));
        assert!(rows.iter().any(|row| row.contains("Cancelled")));
        assert!(!rows.iter().any(|row| row.contains("Explore")));
        assert!(!rows.iter().any(|row| row.contains("agent")));
        assert!(!rows.iter().any(|row| row.contains("tokens")));
        assert!(!rows.iter().any(|row| row.contains("tool uses")));
    }

    #[test]
    fn notices_use_shared_dot_rows_and_diagnostics_remain_opt_in() {
        let mut hidden = post_startup_app(None);
        hidden.add_diagnostic("internal detail".to_string());
        assert!(!rendered_rows(&hidden, 100, 14)
            .iter()
            .any(|row| row.contains("internal detail")));

        let mut app = post_startup_app(None);
        app.show_internals = true;
        app.add_diagnostic("internal detail".to_string());
        app.apply(EventUpdate::Banner {
            severity: crate::events::BannerSeverity::Warning,
            message: "needs attention".to_string(),
            url: None,
        });
        app.apply(EventUpdate::Banner {
            severity: crate::events::BannerSeverity::RecoverableError,
            message: "try again".to_string(),
            url: None,
        });
        app.apply(EventUpdate::Banner {
            severity: crate::events::BannerSeverity::BlockingError,
            message: "fatal condition".to_string(),
            url: None,
        });

        let rows = rendered_rows(&app, 100, 14);
        for message in [
            "internal detail",
            "needs attention",
            "try again",
            "fatal condition",
        ] {
            assert!(
                rows.iter().any(|row| row.contains(message)),
                "missing {message}"
            );
        }
        assert!(!rows.iter().any(|row| row.contains("debug")));
        assert!(!rows.iter().any(|row| row.contains("warn:")));
        assert!(!rows.iter().any(|row| row.contains("retry:")));
        assert!(!rows.iter().any(|row| row.contains("error:")));
    }

    #[test]
    fn arrows_edit_the_prompt_and_shift_enter_inserts_a_newline() {
        let mut app = App::new(None);
        for character in "ab\\cd".chars() {
            app.push_input(character);
        }

        handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press));
        handle_key(
            &mut app,
            key_with_modifiers(KeyCode::Char('X'), KeyModifiers::NONE),
        );
        assert_eq!(app.input(), "ab\\Xcd");

        handle_key(&mut app, key(KeyCode::Backspace, KeyEventKind::Press));
        handle_key(
            &mut app,
            key_with_modifiers(KeyCode::Enter, KeyModifiers::SHIFT),
        );
        app.push_input('n');
        assert_eq!(app.input(), "ab\\\nncd");
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Send("ab\\\nncd".to_string())
        );
    }

    #[test]
    fn prompt_uses_full_width_rules_hint_and_no_shortcut_bar() {
        let app = App::new(None);
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("prompt should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let top_rule = rows
            .iter()
            .position(|row| row.chars().all(|character| character == '─'))
            .expect("prompt top rule should be visible");

        assert!(top_rule > 0);
        assert!(rows[top_rule - 1].trim().is_empty());
        assert_eq!(rows[top_rule].chars().count(), 60);
        assert!(rows[top_rule + 1].starts_with("❯ "));
        assert!(rows.iter().any(|row| row.starts_with("  / for commands")));
        assert!(!rows.iter().any(|row| row.contains("^N")));
    }

    #[test]
    fn session_picker_replaces_prompt_without_overlay_or_history_rows() {
        let mut app = App::new(None);
        app.set_sessions(vec![SessionMetadata {
            session_id: SessionId::from("session-1"),
            start_time: "2026-08-31T12:00:00Z".to_string(),
            modified_time: "2026-08-31T12:01:00Z".to_string(),
            summary: Some("first session".to_string()),
            is_remote: false,
            client_name: None,
            last_client_name: None,
        }]);
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("picker should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows
            .iter()
            .any(|row| row.contains("Select a session to resume")));
        assert!(rows.iter().any(|row| row.contains("❯")));
        assert!(!rows.iter().any(|row| row.contains('┌')));
        assert!(!rows.iter().any(|row| row.contains('│')));
        assert!(!rows.iter().any(|row| row.contains("? for shortcuts")));
        assert!(app.entries().is_empty());
    }

    #[test]
    fn context_renders_session_usage_without_transcript_output() {
        let mut app = post_startup_app(Some("gpt-5".to_string()));
        app.set_usage(
            UsageMetricsSnapshot {
                total_nano_aiu: Some(1.0),
                total_premium_request_cost: 2.0,
                total_user_requests: 3,
                total_api_duration_ms: 4,
                current_model: Some("gpt-5".to_string()),
            },
            None,
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("context view should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("Context Usage")));
        assert!(rows.iter().any(|row| row.contains("Session usage")));
        assert!(rows.iter().any(|row| row.contains("Session cost:")));
        assert!(!rows.iter().any(|row| row.contains("usage and context")));
        assert!(!app.picker_is_open());
        assert!(app.entries().is_empty());
    }

    #[test]
    fn todos_are_a_capped_live_block_above_input() {
        let mut app = App::new(None);
        app.set_fleet_active(true);
        app.set_todos(TodoSnapshot {
            rows: (0..8)
                .map(|index| TodoRowSnapshot {
                    id: format!("todo-{index}"),
                    title: format!("Task {index}"),
                    description: String::new(),
                    status: if index % 2 == 0 {
                        "pending".to_string()
                    } else {
                        "in_progress".to_string()
                    },
                })
                .collect(),
            dependencies: Vec::new(),
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("todos should render live");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("Fleet todos")));
        assert!(rows
            .iter()
            .any(|row| row.contains("… +2 pending, 2 in progress")));
        assert!(!rows.iter().any(|row| row.contains('┌')));
        assert!(app.entries().is_empty());
    }

    #[test]
    fn todo_live_block_uses_reference_status_glyphs() {
        let mut app = App::new(None);
        app.set_fleet_active(true);
        app.set_todos(TodoSnapshot {
            rows: vec![
                TodoRowSnapshot {
                    id: "done".to_string(),
                    title: "Done task".to_string(),
                    description: String::new(),
                    status: "completed".to_string(),
                },
                TodoRowSnapshot {
                    id: "working".to_string(),
                    title: "Working task".to_string(),
                    description: String::new(),
                    status: "in_progress".to_string(),
                },
                TodoRowSnapshot {
                    id: "pending".to_string(),
                    title: "Pending task".to_string(),
                    description: String::new(),
                    status: "pending".to_string(),
                },
            ],
            dependencies: Vec::new(),
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("todos should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("✓ Done task")));
        assert!(rows.iter().any(|row| row.contains("◼ Working task")));
        assert!(rows.iter().any(|row| row.contains("◻ Pending task")));
    }

    #[test]
    fn edit_approval_previews_the_diff_like_claude() {
        let mut app = App::new(None);
        let path = app.working_directory.join("hello.py");
        let (respond_to, _response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Edit,
            tool_name: "apply_patch".to_string(),
            details: path.display().to_string(),
            preview: Some("@@ -4,2 +4,3 @@\n \n+def goodbye(name):\n if True:\n".to_string()),
            respond_to,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("edit approval should render inline");
        let rows = terminal_rows(&terminal);
        let text = rows.join("\n");
        assert!(text.contains("Edit file hello.py"), "{text}");
        assert!(text.contains("5 +def goodbye(name):"), "{text}");
        let request = app
            .resolve_approval(ApprovalDecision::ApproveOnce)
            .expect("edit approval should resolve");
        assert_eq!(request.category, ApprovalCategory::Edit);
        assert!(
            !app.entries()
                .iter()
                .any(|entry| matches!(entry, ChatEntry::Approval { .. })),
            "an approved edit leaves no approval notice"
        );
        assert!(text.contains("╌╌╌"), "{text}");
        assert!(
            text.contains("Do you want to make this edit to hello.py?"),
            "{text}"
        );
        assert!(text.contains("Yes, allow all edits this session"), "{text}");
    }

    #[test]
    fn approval_replaces_input_with_borderless_choices() {
        let mut app = App::new(None);
        let (respond_to, _response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Shell,
            tool_name: "bash".to_string(),
            details: "cargo test".to_string(),
            preview: None,
            respond_to,
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("approval should render inline");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("Bash(cargo test)")));
        assert!(rows.iter().any(|row| row.contains("⎿  cargo test")));
        assert!(rows.iter().any(|row| row.contains("Allow once")));
        assert!(rows.iter().any(|row| row.contains("Deny")));
        assert!(!rows.iter().any(|row| row.contains('┌')));
        assert!(!rows.iter().any(|row| row.contains("y allow once")));
    }

    #[test]
    fn pending_approval_stays_in_picker_until_one_outcome_is_committed() {
        let mut app = App::new(None);
        let (respond_to, _response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Shell,
            tool_name: "bash".to_string(),
            details: "cargo test".to_string(),
            preview: None,
            respond_to,
        });
        let mut screen = ScreenModel::default();
        let mut terminal = Terminal::with_options(TestBackend::new(100, 24), terminal_options())
            .expect("inline terminal should initialize");

        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        assert!(!app.entries().iter().any(|entry| matches!(
            entry,
            ChatEntry::Approval {
                status: super::ApprovalStatus::Pending,
                ..
            }
        )));
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .expect("pending approval should render through the picker");
        let rows = terminal_rows(&terminal);
        assert!(!rows
            .iter()
            .any(|row| row.contains("shell (bash) pending: cargo test")));
        assert_eq!(screen.committed_count(), 0);

        let request = app
            .resolve_approval(ApprovalDecision::ApproveOnce)
            .expect("approval should resolve");
        let _ = request.respond_to.send(ApprovalDecision::ApproveOnce);
        apply_pending_changes(&mut app, &mut screen, &mut terminal);
        assert_eq!(
            app.entries()
                .iter()
                .filter(|entry| matches!(entry, ChatEntry::Approval { .. }))
                .count(),
            1
        );
        assert!(matches!(
            app.entries().last(),
            Some(ChatEntry::Approval {
                status: super::ApprovalStatus::ApprovedOnce,
                ..
            })
        ));
        assert_eq!(screen.committed_count(), 1);
    }

    #[tokio::test]
    async fn approval_escape_denies_the_pending_request() {
        let mut app = App::new(None);
        let (respond_to, response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Shell,
            tool_name: "bash".to_string(),
            details: "cargo test".to_string(),
            preview: None,
            respond_to,
        });

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press)),
            UiAction::Approval(crate::permissions::ApprovalDecision::Deny)
        );
        let request = app
            .resolve_approval(crate::permissions::ApprovalDecision::Deny)
            .expect("approval should still be queued");
        request
            .respond_to
            .send(crate::permissions::ApprovalDecision::Deny)
            .expect("test response receiver should still be open");
        assert_eq!(
            response.await.expect("approval response should arrive"),
            crate::permissions::ApprovalDecision::Deny
        );
        assert!(app.pending_approval().is_none());
        assert!(!app.picker_is_open());
    }

    #[tokio::test]
    async fn approval_picker_remains_authoritative_until_fifo_resolution() {
        let mut app = App::new(None);
        let (first_sender, first_response) = tokio::sync::oneshot::channel();
        let (second_sender, second_response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Shell,
            tool_name: "first".to_string(),
            details: "first command".to_string(),
            preview: None,
            respond_to: first_sender,
        });
        app.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Shell,
            tool_name: "second".to_string(),
            details: "second command".to_string(),
            preview: None,
            respond_to: second_sender,
        });

        assert_eq!(handle_key(&mut app, ctrl_key('k')), UiAction::None);
        assert!(app.picker_is_open());
        assert_eq!(
            app.pending_approval()
                .expect("front approval should remain pending")
                .tool_name,
            "first"
        );

        let request = app
            .resolve_approval(ApprovalDecision::ApproveOnce)
            .expect("first approval should resolve");
        request
            .respond_to
            .send(ApprovalDecision::ApproveOnce)
            .expect("first response receiver should remain open");
        assert!(app.picker_is_open());
        assert_eq!(
            app.pending_approval()
                .expect("second approval should advance to the front")
                .tool_name,
            "second"
        );
        assert!(app.entries().iter().all(|entry| !matches!(
            entry,
            ChatEntry::Approval {
                status: super::ApprovalStatus::Pending,
                ..
            }
        )));
        assert_eq!(
            app.entries()
                .iter()
                .filter(|entry| matches!(
                    entry,
                    ChatEntry::Approval {
                        status: super::ApprovalStatus::ApprovedOnce,
                        ..
                    }
                ))
                .count(),
            1
        );

        let request = app
            .resolve_approval(ApprovalDecision::Deny)
            .expect("second approval should resolve");
        request
            .respond_to
            .send(ApprovalDecision::Deny)
            .expect("second response receiver should remain open");
        assert!(!app.picker_is_open());
        assert_eq!(
            first_response.await.expect("first response should arrive"),
            ApprovalDecision::ApproveOnce
        );
        assert_eq!(
            second_response
                .await
                .expect("second response should arrive"),
            ApprovalDecision::Deny
        );
        assert_eq!(
            app.entries()
                .iter()
                .filter(|entry| matches!(
                    entry,
                    ChatEntry::Approval {
                        status: super::ApprovalStatus::Denied,
                        ..
                    }
                ))
                .count(),
            1
        );
    }

    #[test]
    fn long_picker_titles_show_position_and_keep_five_rows() {
        let mut tools = App::new(None);
        tools.open_tool_picker();
        let rows = rendered_rows(&tools, 100, 16);
        assert!(rows
            .iter()
            .any(|row| row.contains(&format!("Select tools (1 of {TOOL_COUNT}):"))));
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("[✓]") || row.contains("[ ]"))
                .count(),
            MAX_PICKER_ROWS
        );

        let mut skills = App::new(None);
        skills.set_skill_catalog(long_skill_catalog(6));
        skills.open_skill_picker();
        let rows = rendered_rows(&skills, 100, 16);
        assert!(rows
            .iter()
            .any(|row| row.contains("Select skills (1 of 6):")));
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("[✓]") || row.contains("[ ]"))
                .count(),
            MAX_PICKER_ROWS
        );

        handle_key(&mut skills, key(KeyCode::Down, KeyEventKind::Press));
        let rows = rendered_rows(&skills, 100, 16);
        assert!(rows
            .iter()
            .any(|row| row.contains("Select skills (2 of 6):")));
    }

    #[test]
    fn five_hundred_sessions_cover_shared_window_navigation_and_arrows() {
        let mut app = App::new(None);
        app.set_sessions(test_sessions(500));

        let rows = rendered_rows(&app, 120, 18);
        assert!(rows.iter().any(|row| row.contains("(1 of 500)")));
        let option_rows = rows
            .iter()
            .filter(|row| row.contains("session-"))
            .collect::<Vec<_>>();
        assert_eq!(option_rows.len(), MAX_PICKER_ROWS);
        assert!(option_rows.iter().any(|row| row.contains("❯")));
        assert!(option_rows.iter().any(|row| row.contains("↓")));

        for _ in 0..6 {
            handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        }
        handle_key(&mut app, key(KeyCode::Up, KeyEventKind::Press));
        let rows = rendered_rows(&app, 120, 18);
        let option_rows = rows
            .iter()
            .filter(|row| row.contains("session-"))
            .collect::<Vec<_>>();
        assert!(option_rows.iter().any(|row| row.contains("↑")));
        assert!(option_rows.iter().any(|row| row.contains("↓")));
        assert!(option_rows.iter().any(|row| row.contains("❯")));

        app.selected_item = 0;
        app.picker_window_start = 0;
        handle_key(&mut app, key(KeyCode::Up, KeyEventKind::Press));
        assert_eq!(app.selected_item, 499);
        assert_eq!(app.picker_window_start, 495);
        let rows = rendered_rows(&app, 120, 18);
        let option_rows = rows
            .iter()
            .filter(|row| row.contains("session-"))
            .collect::<Vec<_>>();
        assert!(option_rows.iter().any(|row| row.contains("❯")));
        assert!(!option_rows.iter().any(|row| row.contains("↓")));

        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        assert_eq!(app.selected_item, 0);
        assert_eq!(app.picker_window_start, 0);

        handle_key(&mut app, key(KeyCode::PageDown, KeyEventKind::Press));
        assert_eq!(app.selected_item, MAX_PICKER_ROWS);
        handle_key(&mut app, key(KeyCode::PageUp, KeyEventKind::Press));
        assert_eq!(app.selected_item, 0);

        handle_key(&mut app, key(KeyCode::Char('j'), KeyEventKind::Press));
        assert_eq!(app.selected_item, 1);
        handle_key(&mut app, ctrl_key('p'));
        assert_eq!(app.selected_item, 0);
        handle_key(&mut app, ctrl_key('n'));
        assert_eq!(app.selected_item, 1);
        handle_key(&mut app, key(KeyCode::Char('k'), KeyEventKind::Press));
        assert_eq!(app.selected_item, 0);
    }

    #[test]
    fn numeric_selection_and_multi_select_toggle_are_immediate() {
        let mut sessions = App::new(None);
        sessions.set_sessions(test_sessions(3));
        assert_eq!(
            handle_key(&mut sessions, key(KeyCode::Char('2'), KeyEventKind::Press)),
            UiAction::Resume(SessionId::from("session-1"))
        );
        assert!(!sessions.picker_is_open());

        let mut tools = App::new(None);
        tools.open_tool_picker();
        assert!(tools.picker_toolset.contains_at(0));
        assert_eq!(
            handle_key(&mut tools, key(KeyCode::Char('1'), KeyEventKind::Press)),
            UiAction::None
        );
        assert!(!tools.picker_toolset.contains_at(0));
        assert!(tools.picker_is_open());
    }

    #[test]
    fn picker_rendering_handles_zero_and_one_cell_viewports_without_history_rows() {
        let mut app = App::new(None);
        app.set_sessions(test_sessions(1));

        for (width, height) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
            let mut terminal =
                Terminal::new(TestBackend::new(width, height)).expect("test terminal");
            terminal
                .draw(|frame| draw(frame, &app))
                .expect("narrow picker should render");
        }
        assert!(app.entries().is_empty());
    }

    #[test]
    fn prompt_software_cursor_reverses_middle_and_end_cells() {
        let mut app = App::new(None);
        for character in "abcd".chars() {
            app.push_input(character);
        }
        handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press));

        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("middle cursor should render");
        let top_rule = (0..terminal.backend().buffer().area.height)
            .find(|y| {
                (0..terminal.backend().buffer().area.width)
                    .all(|x| terminal.backend().buffer()[(x, *y)].symbol() == "─")
            })
            .expect("prompt top rule should be visible");
        assert_eq!(terminal.backend().buffer()[(4, top_rule + 1)].symbol(), "c");
        assert!(terminal.backend().buffer()[(4, top_rule + 1)]
            .style()
            .add_modifier
            .contains(Modifier::REVERSED));

        handle_key(&mut app, key(KeyCode::End, KeyEventKind::Press));
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("end cursor should render");
        assert_eq!(terminal.backend().buffer()[(6, top_rule + 1)].symbol(), " ");
        assert!(terminal.backend().buffer()[(6, top_rule + 1)]
            .style()
            .add_modifier
            .contains(Modifier::REVERSED));
    }

    #[test]
    fn prompt_hides_ordinary_hint_after_first_typed_character() {
        let mut app = App::new(None);
        app.push_input('x');
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("typed prompt should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(!rows.iter().any(|row| row.contains("? for shortcuts")));
    }

    #[test]
    fn prompt_budget_keeps_three_rows_and_centers_long_input_cursor() {
        let mut app = App::new(None);
        app.insert_paste("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
        app.move_input_up();
        app.move_input_up();

        let layout = super::prompt_layout(&app, ratatui::layout::Rect::new(0, 0, 80, 12));
        assert_eq!(layout.input_rows, 8);
        assert_eq!(layout.footer_rows, 0);
        assert_eq!(
            super::cursor_scroll_start(5, 8, layout.input_rows as usize),
            0
        );

        let empty = App::new(None);
        let empty_layout = super::prompt_layout(&empty, ratatui::layout::Rect::new(0, 0, 80, 12));
        assert_eq!(empty_layout.input_rows, 3);
    }

    #[test]
    fn busy_prompt_dims_marker_keeps_busy_hint_and_uses_prompt_palette() {
        let mut app = App::new(None);
        app.add_user_message("work".to_string());
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("busy prompt should render");

        let top_rule = (0..terminal.backend().buffer().area.height)
            .find(|y| {
                (0..terminal.backend().buffer().area.width)
                    .all(|x| terminal.backend().buffer()[(x, *y)].symbol() == "─")
            })
            .expect("prompt top rule should be visible");
        assert_eq!(
            terminal.backend().buffer()[(0, top_rule)].style().fg,
            Some(palette::PROMPT_BORDER)
        );
        assert!(terminal.backend().buffer()[(0, top_rule + 1)]
            .style()
            .add_modifier
            .contains(Modifier::DIM));
        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("esc to interrupt")));
    }

    #[test]
    fn completions_are_below_the_rule_borderless_capped_and_color_selected() {
        let mut app = post_startup_app(None);
        app.completion = Some(super::CompletionState {
            candidates: (0..8)
                .map(|index| super::CompletionCandidate {
                    command: format!("/command-{index}"),
                    description: "description   with\n collapsed whitespace".to_string(),
                })
                .collect(),
            selected_item: 7,
            token_start: 0,
            token_end: 0,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("completion surface should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let top_rule = rows
            .iter()
            .position(|row| row.chars().all(|character| character == '─'))
            .expect("prompt top rule should be visible");
        let bottom_rule = rows
            .iter()
            .enumerate()
            .skip(top_rule + 1)
            .find(|(_, row)| row.chars().all(|character| character == '─'))
            .map(|(index, _)| index)
            .expect("prompt bottom rule should be visible");
        let completion_rows = &rows[bottom_rule + 1..];
        assert_eq!(completion_rows.len(), 6);
        assert!(completion_rows.iter().all(|row| row.starts_with("  ")));
        assert!(!completion_rows.iter().any(|row| row.contains("commands")));
        assert!(!completion_rows.iter().any(|row| row.contains('›')));
        assert!(completion_rows
            .iter()
            .any(|row| row.contains("collapsed whitespace")));

        let selected_row = bottom_rule + 1 + (7 - 2);
        assert_eq!(
            terminal.backend().buffer()[(2, selected_row as u16)]
                .style()
                .fg,
            Some(palette::SUGGESTION)
        );
        assert_eq!(
            terminal.backend().buffer()[(2, (bottom_rule + 1) as u16)]
                .style()
                .fg,
            Some(palette::INACTIVE)
        );
    }

    #[test]
    fn completions_use_remaining_budget_in_a_twelve_row_frame() {
        let mut app = App::new(None);
        app.completion = Some(super::CompletionState {
            candidates: (0..8)
                .map(|index| super::CompletionCandidate {
                    command: format!("/command-{index}"),
                    description: format!("description {index}"),
                })
                .collect(),
            selected_item: 4,
            token_start: 0,
            token_end: 0,
        });

        let layout = super::prompt_layout(&app, ratatui::layout::Rect::new(0, 0, 80, 12));
        assert_eq!(layout.input_rows, 3);
        assert_eq!(layout.footer_rows, 5);

        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("partial completion surface should render");

        let rows = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let top_rule = rows
            .iter()
            .position(|row| row.chars().all(|character| character == '─'))
            .expect("prompt top rule should be visible");
        let bottom_rule = rows
            .iter()
            .enumerate()
            .skip(top_rule + 1)
            .find(|(_, row)| row.chars().all(|character| character == '─'))
            .map(|(index, _)| index)
            .expect("prompt bottom rule should be visible");
        let completion_rows = &rows[bottom_rule + 1..];
        assert_eq!(completion_rows.len(), 5);
        assert!(completion_rows[2].contains("/command-4"));
        assert_eq!(
            terminal.backend().buffer()[(2, (bottom_rule + 1 + 2) as u16)]
                .style()
                .fg,
            Some(palette::SUGGESTION)
        );
    }

    #[test]
    fn prompt_degrades_without_panicking_in_zero_and_one_row_areas() {
        let app = App::new(None);
        for height in [0, 1] {
            let mut terminal = Terminal::new(TestBackend::new(40, height)).expect("test terminal");
            terminal
                .draw(|frame| draw(frame, &app))
                .expect("tiny prompt should render");
        }
    }

    #[test]
    fn altgr_style_control_alt_characters_are_kept_as_input() {
        let mut app = App::new(None);

        handle_key(
            &mut app,
            key_with_modifiers(
                KeyCode::Char('\\'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
        );

        assert_eq!(app.input(), "\\");
    }

    #[test]
    fn an_unmodified_enter_is_multiline_when_physical_shift_is_held() {
        assert!(super::is_multiline_enter(
            key(KeyCode::Enter, KeyEventKind::Press),
            true,
        ));
    }

    #[test]
    fn accepted_paste_mutates_input_and_requests_redraw() {
        let mut app = App::new(None);

        assert_eq!(
            consume_terminal_event(&mut app, Event::Paste("first\r\nsecond".to_string())),
            Some(UiAction::None)
        );
        assert_eq!(app.input(), "first\nsecond");
    }

    #[test]
    fn character_press_mutates_input_and_requests_redraw() {
        let mut app = App::new(None);

        assert_eq!(
            consume_terminal_event(
                &mut app,
                Event::Key(key(KeyCode::Char('x'), KeyEventKind::Press))
            ),
            Some(UiAction::None)
        );
        assert_eq!(app.input(), "x");
    }

    #[test]
    fn cursor_movement_with_no_action_still_requests_redraw() {
        let mut app = App::new(None);
        app.insert_paste("ab");

        assert_eq!(
            consume_terminal_event(
                &mut app,
                Event::Key(key(KeyCode::Left, KeyEventKind::Press))
            ),
            Some(UiAction::None)
        );
        assert_eq!(
            consume_terminal_event(
                &mut app,
                Event::Key(key(KeyCode::Char('X'), KeyEventKind::Press))
            ),
            Some(UiAction::None)
        );
        assert_eq!(app.input(), "aXb");
    }

    #[test]
    fn non_press_key_event_is_ignored_without_requesting_redraw() {
        let mut app = App::new(None);

        assert_eq!(
            consume_terminal_event(
                &mut app,
                Event::Key(key(KeyCode::Char('x'), KeyEventKind::Release))
            ),
            None
        );
        assert!(app.input().is_empty());
    }
    #[test]
    fn pasted_multiline_text_is_one_normalized_prompt() {
        let mut app = App::new(None);

        app.insert_paste("first\r\nsecond\rthird");

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Send("first\nsecond\nthird".to_string())
        );
    }

    #[test]
    fn input_wraps_by_terminal_cells_and_tracks_wide_cursor_position() {
        let wrapped = super::wrap_input("123456789", 9, 10);

        assert_eq!(wrapped.lines.len(), 2);
        assert_eq!(wrapped.lines[0].to_string(), "❯ 12345678");
        assert_eq!(wrapped.lines[1].to_string(), "  9 ");
        assert_eq!(wrapped.cursor_row, 1);

        let wide = super::wrap_input("ab🙂", "ab🙂".len(), 10);
        assert_eq!(wide.cursor_row, 0);

        let combining = super::wrap_input("e\u{301}x", "e\u{301}".len(), 10);
        assert_eq!(combining.cursor_row, 0);
        assert!(combining.lines[0].to_string().contains("e\u{301}"));
    }

    #[test]
    fn input_wrap_preserves_combining_and_zwj_graphemes_at_narrow_boundaries() {
        let combining_text = "e\u{301}x";
        let combining_end = combining_text.graphemes(true).next().unwrap().len();
        let combining = super::wrap_input(combining_text, combining_end, 3);
        assert_eq!(combining.lines.len(), 2);
        assert_eq!(combining.lines[0].to_string(), "❯ e\u{301}");
        assert_eq!(combining.lines[1].to_string(), "  x");
        assert_eq!(combining.cursor_row, 1);

        let zwj_text = "👩‍💻x";
        let zwj_end = zwj_text.graphemes(true).next().unwrap().len();
        let zwj = super::wrap_input(zwj_text, zwj_end, 3);
        assert_eq!(zwj.lines.len(), 2);
        assert_eq!(zwj.lines[0].to_string(), "❯ 👩‍💻");
        assert_eq!(zwj.lines[1].to_string(), "  x");
        assert_eq!(zwj.cursor_row, 1);
    }

    #[test]
    fn reasoning_is_collapsed_and_diagnostics_require_their_visibility_controls() {
        let mut app = App::new(None);
        app.apply(EventUpdate::Reasoning {
            reasoning_id: "reasoning-1".to_string(),
            content: "internal chain".to_string(),
            agent_id: None,
        });
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-1".to_string(),
            tool_name: "grep".to_string(),
            arguments: None,
            agent_id: None,
        });
        app.add_diagnostic("session resumed");

        let rendered: Vec<String> = super::chat_lines(&app)
            .iter()
            .map(ToString::to_string)
            .filter(|line| !line.is_empty())
            .collect();
        assert!(!rendered.iter().any(|line| line.contains("internal chain")));
        assert!(rendered
            .iter()
            .any(|line| line.to_ascii_lowercase().contains("grep")));
        assert!(!rendered.iter().any(|line| line.contains("session resumed")));
        assert_eq!(handle_key(&mut app, ctrl_key('o')), UiAction::None);
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent {
                    code: KeyCode::Char('i'),
                    modifiers: KeyModifiers::CONTROL,
                    kind: KeyEventKind::Press,
                    state: crossterm::event::KeyEventState::NONE,
                }
            ),
            UiAction::None
        );
        let rendered = super::chat_lines(&app);
        let rendered: Vec<String> = rendered
            .iter()
            .map(ToString::to_string)
            .filter(|line| !line.is_empty())
            .collect();
        assert!(rendered.iter().any(|line| line.contains("internal chain")));
        assert!(rendered
            .iter()
            .any(|line| line.to_ascii_lowercase().contains("grep")));
        assert!(rendered.iter().any(|line| line.contains("session resumed")));
    }

    #[test]
    fn transcript_uses_compact_claude_style_prefixes() {
        let mut app = App::new(None);
        app.add_user_message("Inspect this".to_string());
        app.apply(EventUpdate::Reasoning {
            reasoning_id: "reasoning-1".to_string(),
            content: "Checking the files".to_string(),
            agent_id: None,
        });
        app.apply(EventUpdate::AssistantMessage {
            message_id: "message-1".to_string(),
            content: "Done".to_string(),
            agent_id: None,
        });

        let lines = super::chat_lines(&app);
        assert!(lines[1].to_string().starts_with("❯ Inspect this"));
        assert_eq!(lines[3].to_string(), "✻ Thinking…");
        assert_eq!(lines[5].to_string(), "● Done");
        assert_eq!(lines[3].spans[0].style.fg, Some(Color::Rgb(80, 80, 80)));
        assert!(!app.spinner_visible());
    }

    #[test]
    fn busy_chat_uses_a_source_derived_spinner_row() {
        let mut app = App::new(None);
        app.add_user_message("Inspect this".to_string());

        let lines = super::chat_lines_at_width(&app, 80);
        let spinner_rows = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.to_string().contains('…'))
            .collect::<Vec<_>>();

        assert_eq!(spinner_rows.len(), 1);
        let (index, spinner) = spinner_rows[0];
        assert!(index > 0 && lines[index - 1].to_string().is_empty());
        assert!(spinner.to_string().ends_with(' '));
        assert!(!spinner.to_string().contains("Copilot is responding"));
    }

    #[test]
    fn live_spinner_reserves_the_bottom_rows_in_a_saturated_viewport() {
        let mut app = App::new(None);
        app.add_user_message("Inspect this".to_string());
        let mut screen = ScreenModel::default();
        for index in 0..8 {
            screen
                .start_live(
                    format!("live-{index}"),
                    LiveEntryKind::Other,
                    vec![Line::from(format!("transcript-{index}"))],
                )
                .expect("live entry should be accepted");
        }

        let mut terminal = Terminal::new(TestBackend::new(80, 4)).expect("test terminal");
        terminal
            .draw(|frame| {
                draw_live_chat(
                    frame,
                    &app,
                    &mut screen,
                    frame.area(),
                    super::Platform::default(),
                    app.spinner.started_at_ms,
                )
            })
            .expect("live chat should render");

        let rendered = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rendered[3].contains('…'));
        assert!(rendered[2].trim().is_empty());
        assert!(!rendered[3].contains("transcript-"));
        assert_eq!(screen.committed_count(), 0);
    }

    #[test]
    fn live_spinner_handles_zero_and_one_row_viewports() {
        let mut app = App::new(None);
        app.add_user_message("Inspect this".to_string());

        for height in [0, 1] {
            let mut screen = ScreenModel::default();
            let mut terminal = Terminal::new(TestBackend::new(80, height)).expect("test terminal");
            terminal
                .draw(|frame| {
                    draw_live_chat(
                        frame,
                        &app,
                        &mut screen,
                        frame.area(),
                        super::Platform::default(),
                        app.spinner.started_at_ms,
                    )
                })
                .expect("tiny live chat should render");

            if height == 1 {
                let row = (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                    .collect::<String>();
                assert!(row.contains('…'));
            }
        }
    }

    #[test]
    fn spinner_frames_match_each_platform_and_double_the_endpoints() {
        assert_eq!(
            spinner_frames(SpinnerPlatform::Macos),
            ["·", "✢", "✳", "✶", "✻", "✽", "✽", "✻", "✶", "✳", "✢", "·"]
        );
        assert_eq!(
            spinner_frames(SpinnerPlatform::WindowsLinux),
            ["·", "✢", "*", "✶", "✻", "✽", "✽", "✻", "✶", "*", "✢", "·"]
        );
        assert_eq!(
            spinner_frames(SpinnerPlatform::Ghostty),
            ["·", "✢", "✳", "✶", "✻", "*", "*", "✻", "✶", "✳", "✢", "·"]
        );
        assert_eq!(
            spinner_platform_for(Some("xterm-ghostty"), true),
            SpinnerPlatform::Ghostty
        );
        assert_eq!(
            spinner_platform_for(Some("xterm-256color"), true),
            SpinnerPlatform::Macos
        );
        assert_eq!(
            spinner_platform_for(Some("xterm-256color"), false),
            SpinnerPlatform::WindowsLinux
        );
    }

    #[test]
    fn spinner_frame_changes_only_at_the_120_ms_boundaries() {
        let mut app = App::new(None);
        app.add_user_message("Inspect this".to_string());
        let start = app.spinner.started_at_ms;
        let expected = ["·", "✢", "*", "✶", "✻", "✽", "✽", "✻", "✶", "*", "✢", "·"];

        for (index, glyph) in expected.iter().enumerate() {
            let before = render_spinner_line_for_platform(
                &app,
                80,
                start + index as u64 * 120 + 119,
                SpinnerPlatform::WindowsLinux,
            );
            assert!(before.to_string().starts_with(&format!("{glyph} ")));
            let at_boundary = render_spinner_line_for_platform(
                &app,
                80,
                start + (index as u64 + 1) * 120,
                SpinnerPlatform::WindowsLinux,
            );
            let next_glyph = expected[(index + 1) % expected.len()];
            assert!(at_boundary
                .to_string()
                .starts_with(&format!("{next_glyph} ")));
        }
    }

    #[test]
    fn spinner_verb_precedence_is_stable_for_a_turn_and_resets_on_idle() {
        let mut app = App::new(None);
        app.set_spinner_override(Some("Explicit…".to_string()));
        app.add_user_message("first".to_string());
        assert_eq!(app.spinner.verb, "Explicit…");
        let first_verb = app.spinner.verb.clone();
        let start = app.spinner.started_at_ms;
        assert_eq!(
            render_spinner_line_for_platform(&app, 80, start, SpinnerPlatform::WindowsLinux)
                .to_string()
                .trim_start_matches("· ")
                .split('…')
                .next(),
            Some("Explicit")
        );

        app.apply(EventUpdate::Idle);
        assert!(!app.spinner_visible());
        app.add_user_message("second".to_string());
        assert_eq!(app.spinner.verb, first_verb);
        assert_eq!(
            builtin_spinner_verb(1, "first"),
            builtin_spinner_verb(1, "first")
        );
    }

    #[test]
    fn spinner_verb_uses_the_active_todo_before_the_builtin_list() {
        let mut app = App::new(None);
        app.set_todos(TodoSnapshot {
            rows: vec![TodoRowSnapshot {
                id: "todo-1".to_string(),
                title: "Fallback title".to_string(),
                description: "Inspecting the source".to_string(),
                status: "in_progress".to_string(),
            }],
            dependencies: Vec::new(),
        });
        app.add_user_message("inspect".to_string());
        assert_eq!(app.spinner.verb, "Inspecting the source…");

        let mut title_app = App::new(None);
        title_app.set_todos(TodoSnapshot {
            rows: vec![TodoRowSnapshot {
                id: "todo-2".to_string(),
                title: "Fallback title".to_string(),
                description: "  ".to_string(),
                status: "in-progress".to_string(),
            }],
            dependencies: Vec::new(),
        });
        title_app.add_user_message("inspect".to_string());
        assert_eq!(title_app.spinner.verb, "Fallback title…");
    }

    #[test]
    fn spinner_mode_precedence_is_tool_then_reasoning_then_response_then_requesting() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        assert_eq!(app.spinner_mode(), SpinnerMode::Requesting);
        app.apply(EventUpdate::AssistantDelta {
            message_id: "message-1".to_string(),
            content: "response".to_string(),
            agent_id: None,
        });
        assert_eq!(app.spinner_mode(), SpinnerMode::LiveResponse);
        app.apply(EventUpdate::ReasoningDelta {
            reasoning_id: "reasoning-1".to_string(),
            content: "thinking".to_string(),
            agent_id: None,
        });
        assert_eq!(app.spinner_mode(), SpinnerMode::Reasoning);
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-1".to_string(),
            tool_name: "Read".to_string(),
            arguments: None,
            agent_id: None,
        });
        assert_eq!(app.spinner_mode(), SpinnerMode::ToolUse);
    }

    #[test]
    fn one_sampled_clock_drives_spinner_and_tool_phases_while_idle_and_reduced_motion_stop_motion()
    {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        let start = app.spinner.started_at_ms;
        let header = TranscriptPayload::ToolHeader(ToolHeaderPayload {
            tool_call_id: "clock-tool".to_string(),
            tool_name: "read".to_string(),
            arguments: Some(json!({"file_path": "README.md"})),
            agent_id: None,
            started_at: 0,
            state: ToolCallState::Running,
            cwd: PathBuf::from("/workspace"),
        });

        let before_tick = start + 599;
        let tick = start + 600;
        let spinner_before =
            render_spinner_line_for_platform(&app, 80, before_tick, SpinnerPlatform::WindowsLinux);
        let spinner_at_tick =
            render_spinner_line_for_platform(&app, 80, tick, SpinnerPlatform::WindowsLinux);
        let tool_before = render_transcript_payload_with_clock(
            LiveEntryKind::Tool,
            &header,
            80,
            ToolPlatform::WindowsLinux,
            before_tick,
        );
        let tool_at_tick = render_transcript_payload_with_clock(
            LiveEntryKind::Tool,
            &header,
            80,
            ToolPlatform::WindowsLinux,
            tick,
        );
        assert_ne!(
            spinner_before.to_string().chars().next(),
            spinner_at_tick.to_string().chars().next()
        );
        assert_eq!(tool_before[1].to_string().chars().next(), Some('●'));
        assert_eq!(tool_at_tick[1].to_string().chars().next(), Some(' '));

        app.set_reduced_motion(true);
        let reduced_at_tick =
            render_spinner_line_for_platform(&app, 80, tick, SpinnerPlatform::WindowsLinux);
        assert_eq!(reduced_at_tick.to_string().chars().next(), Some('●'));
        assert_eq!(app.spinner.last_advance_at_ms, start);

        let reduced_schedule = RunLoopSchedule::for_app(&app, false);
        assert_eq!(reduced_schedule.animation_tick, None);
        assert!(!reduced_schedule.redraw);

        app.apply(EventUpdate::Idle);
        app.advance_spinner(tick + 50);
        assert!(!app.spinner_visible());
        assert_eq!(app.spinner.last_advance_at_ms, 0);

        let idle_schedule = RunLoopSchedule::for_app(&app, false);
        assert_eq!(idle_schedule.animation_tick, None);
        assert!(!idle_schedule.redraw);

        let input_schedule = RunLoopSchedule::for_app(&app, true);
        assert_eq!(input_schedule.animation_tick, None);
        assert!(input_schedule.redraw);

        let mut active = App::new(None);
        active.add_user_message("inspect".to_string());
        let active_schedule = RunLoopSchedule::for_app(&active, false);
        assert_eq!(
            active_schedule.animation_tick,
            Some(Duration::from_millis(50))
        );
        assert!(active_schedule.redraw);
    }

    #[test]
    fn reduced_motion_is_static_and_uses_immediate_stall_color() {
        let mut app = App::new(None);
        app.set_reduced_motion(true);
        app.add_user_message("inspect".to_string());
        let start = app.spinner.started_at_ms;
        let line =
            render_spinner_line_for_platform(&app, 80, start + 500, SpinnerPlatform::Ghostty);
        assert!(line.to_string().starts_with("● "));
        assert!(line.spans.iter().all(|span| {
            span.style.fg != Some(palette::CLAUDE_SHIMMER)
                && span.style.fg != Some(Color::Rgb(185, 185, 185))
        }));
        let stalled =
            render_spinner_line_for_platform(&app, 80, start + 5_001, SpinnerPlatform::Ghostty);
        assert_eq!(stalled.spans[0].style.fg, Some(Color::Rgb(171, 43, 63)));
        assert_eq!(app.spinner.displayed_characters, 0);
    }

    #[test]
    fn shimmer_is_grapheme_aware_and_moves_by_mode() {
        let spans = spinner_message_spans(
            "a🙂b",
            palette::CLAUDE,
            palette::CLAUDE_SHIMMER,
            SpinnerMode::Requesting,
            500,
            0.0,
            false,
        );
        assert_eq!(spans[0].style.fg, Some(palette::CLAUDE_SHIMMER));
        assert_eq!(spans[1].style.fg, Some(palette::CLAUDE_SHIMMER));
        assert_eq!(spans[2].style.fg, Some(palette::CLAUDE));

        let reverse = spinner_message_spans(
            "abc",
            palette::CLAUDE,
            palette::CLAUDE_SHIMMER,
            SpinnerMode::LiveResponse,
            2_000,
            0.0,
            false,
        );
        assert!(reverse
            .iter()
            .any(|span| span.style.fg == Some(palette::CLAUDE_SHIMMER)));
    }

    #[test]
    fn tool_flash_is_whole_message_interpolation_and_stall_excludes_tools() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        let start = app.spinner.started_at_ms;
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-1".to_string(),
            tool_name: "Read".to_string(),
            arguments: None,
            agent_id: None,
        });
        let beginning =
            render_spinner_line_for_platform(&app, 80, start, SpinnerPlatform::WindowsLinux);
        let middle =
            render_spinner_line_for_platform(&app, 80, start + 500, SpinnerPlatform::WindowsLinux);
        assert_ne!(beginning.spans[1].style.fg, middle.spans[1].style.fg);
        assert_eq!(
            spinner_stall_intensity(&app, start + 20_000, SpinnerMode::ToolUse),
            0.0
        );
    }

    #[test]
    fn stall_starts_after_three_seconds_smooths_and_resets_on_output() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        let start = app.spinner.started_at_ms;
        assert_eq!(
            spinner_stall_intensity(&app, start + 3_000, SpinnerMode::Requesting),
            0.0
        );
        assert!(spinner_stall_intensity(&app, start + 3_050, SpinnerMode::Requesting) > 0.0);
        assert!(spinner_stall_intensity(&app, start + 5_000, SpinnerMode::Requesting) < 1.0);
        app.apply(EventUpdate::AssistantDelta {
            message_id: "message-1".to_string(),
            content: "new output".to_string(),
            agent_id: None,
        });
        let now = app.animation_elapsed_ms();
        assert_eq!(
            spinner_stall_intensity(&app, now + 100, SpinnerMode::LiveResponse),
            0.0
        );
    }

    #[test]
    fn long_active_tools_reset_stall_timing_before_response_resumes() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        let start = app.spinner.started_at_ms;
        app.spinner.last_output_at_ms = start;
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-1".to_string(),
            tool_name: "Read".to_string(),
            arguments: None,
            agent_id: None,
        });

        app.advance_spinner(start + 10_000);
        assert_eq!(app.spinner.last_output_at_ms, start + 10_000);

        app.apply(EventUpdate::ToolCompleted {
            tool_call_id: "tool-1".to_string(),
            success: true,
            message: None,
            agent_id: None,
            shell_completion: None,
        });
        assert_eq!(
            spinner_stall_intensity(&app, start + 10_001, SpinnerMode::Requesting),
            0.0
        );
    }

    #[test]
    fn streamed_astral_response_counts_utf16_code_units_for_tokens() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        app.apply(EventUpdate::AssistantDelta {
            message_id: "message-1".to_string(),
            content: "🙂a".to_string(),
            agent_id: None,
        });

        assert_eq!(app.spinner.assistant_characters, 3);
    }

    #[test]
    fn spinner_status_gate_formatting_and_token_animation_match_the_spec() {
        assert_eq!(format_elapsed(0), "0s");
        assert_eq!(format_elapsed(12_000), "12s");
        assert_eq!(format_elapsed(65_000), "1m 5s");
        assert_eq!(format_elapsed(3_723_000), "1h 2m 3s");
        assert_eq!(format_elapsed(93_783_000), "1d 2h 3m");
        assert_eq!(format_spinner_tokens(900), "900");
        assert_eq!(format_spinner_tokens(1_000), "1.0k");
        assert_eq!(format_spinner_tokens(12_400), "12.4k");
        assert_eq!(format_spinner_tokens(1_200_000), "1.2m");

        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        let start = app.spinner.started_at_ms;
        app.spinner.displayed_characters = 4_936;
        let before_gate = render_spinner_line_for_platform(
            &app,
            80,
            start + SPINNER_STATUS_AFTER_MS,
            SpinnerPlatform::WindowsLinux,
        );
        assert!(!before_gate.to_string().contains("30s"));
        let after_gate = render_spinner_line_for_platform(
            &app,
            80,
            start + SPINNER_STATUS_AFTER_MS + 1,
            SpinnerPlatform::WindowsLinux,
        );
        assert!(after_gate.to_string().contains("30s"));
        assert!(after_gate.to_string().contains("1.2k tokens"));

        app.spinner.displayed_characters = 0;
        app.spinner.assistant_characters = 400;
        app.advance_spinner(start + 50);
        assert_eq!(app.spinner.displayed_characters, 50);
        app.set_reduced_motion(true);
        app.spinner.assistant_characters = 4_000;
        app.advance_spinner(start + 100);
        assert_eq!(app.spinner.displayed_characters, 4_000);
    }

    #[test]
    fn thinking_status_holds_then_reports_duration_and_glows() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        app.set_reasoning_effort(Some("high".to_string()));
        let start = app.spinner.started_at_ms;
        app.reasoning_live_ids.insert("reasoning-1".to_string());
        assert_eq!(
            thinking_status(&app, start + 500),
            Some(("thinking with high effort".to_string(), true))
        );
        app.reasoning_live_ids.clear();
        app.spinner.thinking_until_ms = Some(start + 2_000);
        app.spinner.thought_until_ms = Some(start + 4_000);
        app.spinner.thought_duration_ms = 1_500;
        assert_eq!(
            thinking_status(&app, start + 1_999),
            Some(("thinking".to_string(), true))
        );
        assert_eq!(
            thinking_status(&app, start + 2_001),
            Some(("thought for 2s".to_string(), false))
        );
        let glowing = super::thinking_status_style(&app, 500).fg;
        let dimmer = super::thinking_status_style(&app, 1_500).fg;
        assert_ne!(glowing, dimmer);
    }

    #[test]
    fn spinner_width_never_overflows_and_idle_cleanup_leaves_no_spinner_history() {
        let mut app = App::new(None);
        app.add_user_message("inspect".to_string());
        app.show_internals = true;
        app.spinner.displayed_characters = 49_600;
        let start = app.spinner.started_at_ms;
        for width in 0..=40 {
            let line = render_spinner_line_for_platform(
                &app,
                width,
                start + 31_000,
                SpinnerPlatform::WindowsLinux,
            );
            assert!(line.width() <= width, "spinner overflow at width {width}");
        }
        app.apply(EventUpdate::Idle);
        assert!(super::chat_lines_at_width(&app, 80)
            .iter()
            .all(|line| !line.to_string().contains("tokens")));
        app.add_user_message("blocked".to_string());
        app.apply(EventUpdate::Banner {
            severity: crate::events::BannerSeverity::BlockingError,
            message: "blocked".to_string(),
            url: None,
        });
        assert!(!app.spinner_visible());
    }

    #[test]
    fn entry_lines_return_body_content_without_transcript_prefixes() {
        let user = super::entry_lines(&ChatEntry::User("Inspect this".to_string()), false, false);
        let assistant = super::entry_lines(
            &ChatEntry::Assistant {
                message_id: "message-1".to_string(),
                content: "Done".to_string(),
                agent_id: None,
            },
            false,
            false,
        );

        assert_eq!(
            user.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["Inspect this"]
        );
        assert_eq!(
            assistant
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["Done"]
        );
        assert!(user
            .iter()
            .chain(&assistant)
            .all(|line| !line.to_string().starts_with(['❯', '⏺', '●'])));
        assert!(user
            .iter()
            .chain(&assistant)
            .flat_map(|line| &line.spans)
            .all(|span| span.style.fg == Some(crate::palette::TEXT)));
    }

    #[test]
    fn long_user_messages_keep_grapheme_edges_and_count_omitted_newlines() {
        let first = "e\u{301}".repeat(2_500);
        let middle = format!("\n{}\n", "m".repeat(5_001));
        let last = "👩\u{200d}💻".repeat(2_500);
        let content = format!("{first}{middle}{last}");

        let truncated = super::truncate_user_content(&content);
        let lines = truncated.split('\n').collect::<Vec<_>>();

        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], first);
        assert_eq!(lines[1], "… +2 lines …");
        assert_eq!(lines[2], last);
    }

    #[test]
    fn user_truncation_marker_survives_the_visual_buffer() {
        let mut app = App::new(None);
        app.add_user_message("x".repeat(10_001));

        let lines = super::chat_lines_at_width(&app, 80);
        let marker_rows = lines
            .iter()
            .filter(|line| line.to_string().contains("… +0 lines …"))
            .count();
        let mut terminal = Terminal::new(TestBackend::new(80, lines.len() as u16))
            .expect("test terminal should initialize");
        terminal
            .draw(|frame| {
                frame.render_widget(ratatui::widgets::Paragraph::new(lines), frame.area())
            })
            .expect("truncated user message should render");

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert_eq!(marker_rows, 1);
        assert!(rendered.contains("… +0 lines …"));
    }

    #[test]
    fn bottom_follow_shows_the_last_word_wrapped_response_row() {
        let mut app = post_startup_app(None);
        app.apply(EventUpdate::AssistantMessage {
            message_id: "message-long".to_string(),
            content: [
                "aaaaaaaaaaaaaaaaaaaa",
                "bbbbbbbbbbbbbbbbbbbb",
                "cccccccccccccccccccc",
                "dddddddddddddddddddd",
                "eeeeeeeeeeeeeeeeeeee",
                "FINAL_RESPONSE_MARKER",
            ]
            .join(" "),
            agent_id: None,
        });
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("test terminal");

        terminal.draw(|frame| draw(frame, &app)).expect("draw TUI");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(rendered.contains("FINAL_RESPONSE_MARKER"));
    }

    #[test]
    fn reasoning_markdown_stays_gray() {
        let lines = super::markdown_lines(
            "# Plan\n\nUse **care** and `inspect`.",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        );

        assert_eq!(lines.len(), 2);
        assert!(lines.iter().flat_map(|line| &line.spans).all(|span| {
            span.style.fg == Some(Color::DarkGray)
                && span.style.add_modifier.contains(Modifier::ITALIC)
        }));
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
    }

    #[test]
    fn markdown_formats_lists_emphasis_and_code() {
        let lines =
            super::markdown_lines("## Result\n\n- **ready**\n- `cargo test`", Style::default());

        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].to_string(), "Result");
        assert_eq!(lines[1].to_string(), "* ready");
        assert_eq!(lines[2].to_string(), "* cargo test");
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(lines[1].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(lines[1].spans[1].style.fg, None);
        assert_eq!(lines[2].spans[1].style.fg, Some(Color::Rgb(242, 204, 96)));
    }

    #[test]
    fn assistant_h1_uses_inherited_heading_modifiers_and_two_trailing_newlines() {
        let lines = super::entry_lines(
            &ChatEntry::Assistant {
                message_id: "message-heading".to_string(),
                content: "# Result".to_string(),
                agent_id: None,
            },
            false,
            false,
        );

        assert_eq!(
            lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["Result", ""]
        );
        let style = lines[0].spans[0].style;
        assert_eq!(style.fg, Some(crate::palette::TEXT));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::ITALIC));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn assistant_markdown_changes_do_not_change_user_markdown() {
        let lines = super::entry_lines(
            &ChatEntry::User("~~literal~~ and `code`".to_string()),
            false,
            false,
        );

        assert_eq!(lines[0].to_string(), "literal and code");
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::CROSSED_OUT));
        let code = lines[0]
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "code")
            .expect("user inline code span");
        assert_eq!(code.style.fg, Some(Color::Rgb(242, 204, 96)));
    }

    #[test]
    fn nested_assistant_markdown_keeps_semantics_without_transcript_prefixes() {
        let lines = super::entry_lines(
            &ChatEntry::Assistant {
                message_id: "nested-heading".to_string(),
                content: "# Nested".to_string(),
                agent_id: Some("agent-1".to_string()),
            },
            false,
            false,
        );
        let rendered = render_entry_lines(
            crate::screen_model::LiveEntryKind::AssistantNested,
            &lines,
            40,
        );

        assert_eq!(
            rendered.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec!["Nested", ""]
        );
        assert!(rendered
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| !span.content.contains('●')));
    }

    #[test]
    fn live_and_committed_assistant_code_blocks_have_identical_rows() {
        let content = "```rust\nfn main() { let value = 42; }\n```";
        let mut app = App::new(None);
        app.apply(EventUpdate::AssistantDelta {
            message_id: "message-code".to_string(),
            content: content.to_string(),
            agent_id: None,
        });
        let live_changes = app.take_screen_changes();

        app.apply(EventUpdate::AssistantMessage {
            message_id: "message-code".to_string(),
            content: content.to_string(),
            agent_id: None,
        });
        let committed_changes = app.take_screen_changes();

        let rows = |changes: &[ScreenChange]| {
            let entry = changes.iter().find_map(|change| match change {
                ScreenChange::Upsert(entry) => Some(entry),
                ScreenChange::Reset | ScreenChange::Remove(_) => None,
            });
            let entry = entry.expect("assistant screen change");
            render_transcript_payload(entry.kind(), entry.payload(), 40)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };

        assert_eq!(rows(&live_changes), rows(&committed_changes));
    }

    #[test]
    fn markdown_renders_tables_as_aligned_terminal_rows() {
        let lines = super::markdown_lines(
            "| OS | Version |\n| --- | ---: |\n| Windows | 11 |\n| Ubuntu | 24.04 |",
            Style::default(),
        );
        let rendered: Vec<String> = lines.iter().map(ToString::to_string).collect();

        assert_eq!(
            rendered,
            vec![
                "OS      | Version",
                "--------+--------",
                "Windows |      11",
                "Ubuntu  |   24.04",
            ]
        );
        assert!(lines[0]
            .spans
            .iter()
            .all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
    }

    #[test]
    fn shell_commands_and_results_are_visible_without_internals() {
        let mut app = App::new(None);
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-shell".to_string(),
            tool_name: "powershell".to_string(),
            arguments: Some(serde_json::json!({ "command": "Get-Date" })),
            agent_id: None,
        });
        app.apply(EventUpdate::ToolCompleted {
            tool_call_id: "tool-shell".to_string(),
            success: true,
            message: Some("Monday, August 31, 2026".to_string()),
            agent_id: None,
            shell_completion: None,
        });

        let rendered: Vec<String> = super::chat_lines(&app)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(rendered.iter().any(|line| line.contains("Get-Date")));
        assert!(rendered
            .iter()
            .any(|line| line.contains("Monday, August 31, 2026")));
    }

    #[test]
    fn frame_has_context_footer_but_no_extra_status_metadata() {
        let mut app = post_startup_app(Some("gpt-5".to_string()));
        app.working_directory = PathBuf::from("C:\\dev\\picopilot");
        app.set_reasoning_effort(Some("high".to_string()));

        let rows = rendered_rows(&app, 100, 18);

        assert!(rows
            .iter()
            .any(|row| row.contains("Context: ?.?K/ ?K | gpt-5 - high")));
        assert!(!rows.iter().any(|row| row.contains("high reasoning")));
        assert!(!rows.iter().any(|row| row.contains("autopilot")));
        assert!(!rows.iter().any(|row| row.contains("tools 7/7")));
    }

    #[test]
    fn hostile_display_surfaces_never_write_controls_to_the_backend() {
        const HOSTILE: &str = "hostile \u{1b}[31mred\u{1b}]0;title\u{07} bell\u{009b}2J";

        let assert_safe = |surface: &str, app: &App| {
            let mut terminal = Terminal::new(TestBackend::new(160, 30)).expect("test terminal");
            terminal
                .draw(|frame| draw(frame, app))
                .expect("surface should render");
            assert!(
                terminal.backend().buffer().content().iter().all(|cell| {
                    cell.symbol().chars().all(|character| {
                        !character.is_control() && !(('\u{0080}'..='\u{009f}').contains(&character))
                    })
                }),
                "surface {surface} wrote a prohibited control"
            );
        };

        let mut status = App::new_with_working_directory(
            Some(HOSTILE.to_string()),
            &PathBuf::from(format!("C:\\project\\{HOSTILE}")),
        );
        status.set_reasoning_effort(Some(HOSTILE.to_string()));
        assert_safe("status", &status);

        let mut sessions = App::new(None);
        sessions.set_sessions(vec![SessionMetadata {
            session_id: SessionId::from(HOSTILE),
            start_time: HOSTILE.to_string(),
            modified_time: HOSTILE.to_string(),
            summary: Some(HOSTILE.to_string()),
            is_remote: false,
            client_name: None,
            last_client_name: None,
        }]);
        assert_safe("sessions", &sessions);

        let mut models = App::new(None);
        models.set_models(vec![Model {
            id: HOSTILE.to_string(),
            name: HOSTILE.to_string(),
            default_reasoning_effort: Some(HOSTILE.to_string()),
            supported_reasoning_efforts: Some(vec![HOSTILE.to_string()]),
            supported_context_tiers: Some(vec![HOSTILE.to_string()]),
            ..Model::default()
        }]);
        assert_safe("models", &models);

        let mut usage = App::new(None);
        usage.set_usage(
            UsageMetricsSnapshot {
                total_nano_aiu: Some(1.0),
                total_premium_request_cost: 2.0,
                total_user_requests: 3,
                total_api_duration_ms: 4,
                current_model: Some(HOSTILE.to_string()),
            },
            Some(ContextAttributionSnapshot {
                model_id: HOSTILE.to_string(),
                total_tokens: 10,
                prompt_token_limit: 20,
                categories: vec![ContextCategorySnapshot {
                    label: HOSTILE.to_string(),
                    tokens: 10,
                }],
                compactions: 1,
            }),
        );
        assert_safe("usage", &usage);

        let mut todos = App::new(None);
        todos.set_fleet_active(true);
        todos.set_todos(TodoSnapshot {
            rows: vec![TodoRowSnapshot {
                id: "todo-1".to_string(),
                title: HOSTILE.to_string(),
                description: HOSTILE.to_string(),
                status: HOSTILE.to_string(),
            }],
            dependencies: vec![TodoDependencySnapshot {
                todo_id: "todo-1".to_string(),
                depends_on: HOSTILE.to_string(),
            }],
        });
        assert_safe("todos", &todos);

        let skill_root = SkillRoot {
            path: PathBuf::from(HOSTILE),
            source: SkillRootSource::Project,
        };
        let catalog = SkillCatalog::from_parts(
            vec![skill_root.clone()],
            vec![Skill {
                name: HOSTILE.to_string(),
                description: HOSTILE.to_string(),
                user_invocable: true,
                directory: PathBuf::from(format!("{HOSTILE}\\skill")),
                root: skill_root,
            }],
            Vec::new(),
        );
        let mut skills = App::new(None);
        skills.set_skill_catalog(catalog.clone());
        skills.open_skill_picker();
        assert_safe("skills", &skills);

        let mut completion = App::new(None);
        completion.set_skill_catalog(catalog);
        completion.push_input('/');
        assert_safe("completion", &completion);

        let (respond_to, _response) = tokio::sync::oneshot::channel();
        let mut approval = App::new(None);
        approval.enqueue_approval(ApprovalRequest {
            category: ApprovalCategory::Shell,
            tool_name: HOSTILE.to_string(),
            details: HOSTILE.to_string(),
            preview: None,
            respond_to,
        });
        assert_safe("approval", &approval);
    }

    #[test]
    fn tool_picker_supports_toggle_shell_only_all_and_apply() {
        let mut app = App::new(None);

        assert_eq!(handle_key(&mut app, ctrl_key('k')), UiAction::LoadTools);
        app.open_tool_picker();
        assert!(app.modal_is_open());
        assert_eq!(app.toolset(), Toolset::all());

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char(' '), KeyEventKind::Press)),
            UiAction::None
        );
        assert!(!app.picker_toolset.contains(CANONICAL_TOOLS[0]));
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('s'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(app.picker_toolset, Toolset::shell_only());
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('a'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(app.picker_toolset, Toolset::all());
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::ApplyToolset(Toolset::all())
        );
        assert!(!app.modal_is_open());
    }

    #[test]
    fn tool_picker_navigation_toggles_the_selected_tool() {
        let mut app = App::new(None);
        app.open_tool_picker();

        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Char(' '), KeyEventKind::Press));

        assert_eq!(app.selected_item, 1);
        assert!(!app.picker_toolset.contains_at(1));
        assert_eq!(TOOL_COUNT, CANONICAL_TOOLS.len());
    }

    #[test]
    fn tool_picker_renders_inline_checkbox_state() {
        let mut app = App::new(None);
        app.set_toolset(Toolset::shell_only());
        app.open_tool_picker();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("tool picker should render");

        let rendered = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rendered.iter().any(|line| line.contains("[✓]")));
        assert!(rendered.iter().any(|line| line.contains("[ ]")));
        assert!(rendered
            .iter()
            .any(|line| line.contains("powershell") || line.contains("bash")));
        assert!(!rendered.iter().any(|line| line.contains('┌')));
    }

    #[test]
    fn skill_picker_supports_toggle_none_all_and_apply() {
        let mut app = App::new(None);
        app.set_skill_catalog(test_skill_catalog());

        assert_eq!(handle_key(&mut app, ctrl_key('s')), UiAction::LoadSkills);
        app.open_skill_picker();
        assert!(app.modal_is_open());

        handle_key(&mut app, key(KeyCode::Char(' '), KeyEventKind::Press));
        assert!(app.picker_skill_selection.contains("rust-review"));
        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Char(' '), KeyEventKind::Press));
        assert!(app.picker_skill_selection.contains("runbook-extended"));

        handle_key(&mut app, key(KeyCode::Char('n'), KeyEventKind::Press));
        assert!(app.picker_skill_selection.is_empty());
        handle_key(&mut app, key(KeyCode::Char('a'), KeyEventKind::Press));
        assert_eq!(app.picker_skill_selection.len(), 4);
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::ApplySkills(SkillSelection::from_names(
                &test_skill_catalog(),
                [
                    "rust-review",
                    "runbook-extended",
                    "runbook",
                    "internal-helper",
                ],
            ))
        );
        assert!(!app.modal_is_open());
    }

    #[test]
    fn skill_picker_cancel_and_blocked_state_leave_active_selection_unchanged() {
        let mut app = App::new(None);
        let catalog = test_skill_catalog();
        app.set_skill_catalog(catalog.clone());
        app.set_skill_selection(SkillSelection::from_names(&catalog, ["rust-review"]));
        app.open_skill_picker();
        handle_key(&mut app, key(KeyCode::Char(' '), KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press));

        assert_eq!(
            app.skill_selection(),
            &SkillSelection::from_names(&catalog, ["rust-review"])
        );
        app.status.busy = true;
        assert!(app.skill_selection_change_is_blocked());
    }

    #[test]
    fn skill_picker_shortcut_ignores_key_release_events() {
        let mut app = App::new(None);

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('s'), KeyEventKind::Release)),
            UiAction::None
        );
        assert_eq!(handle_key(&mut app, ctrl_key('s')), UiAction::LoadSkills);
    }

    #[test]
    fn skill_picker_renders_inline_description() {
        let mut app = App::new(None);
        app.set_skill_catalog(test_skill_catalog());
        app.open_skill_picker();
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("skill picker should render");

        let rendered = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rendered.iter().any(|line| line.contains("[ ]")));
        assert!(rendered.iter().any(|line| line.contains("rust-review")));
        assert!(rendered
            .iter()
            .any(|line| line.contains("Review Rust code")));
        assert!(!rendered.iter().any(|line| line.contains('┌')));
    }

    #[test]
    fn slash_completion_filters_invocable_skills_and_submits_with_enter() {
        let mut app = App::new(None);
        app.set_skill_catalog(test_skill_catalog());
        for character in "/r".chars() {
            app.push_input(character);
        }

        let candidates = app
            .completion
            .as_ref()
            .expect("slash completion should open")
            .candidates
            .iter()
            .map(|candidate| candidate.command.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            candidates,
            vec!["/resume", "/rust-review", "/runbook-extended", "/runbook"]
        );

        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Send("/r".to_string())
        );
        assert!(app.input().is_empty());
        assert!(app.completion.is_none());

        let mut hidden = App::new(None);
        hidden.set_skill_catalog(test_skill_catalog());
        for character in "/internal".chars() {
            hidden.push_input(character);
        }
        assert!(hidden.completion.is_none());
    }

    #[test]
    fn exact_slash_completion_outranks_longer_prefixes_and_submits() {
        let mut app = App::new(None);
        app.set_skill_catalog(test_skill_catalog());
        for character in "/runbook".chars() {
            app.push_input(character);
        }

        assert_eq!(
            app.completion.as_ref().unwrap().candidates[0].command,
            "/runbook"
        );
        assert_eq!(app.completion.as_ref().unwrap().candidates.len(), 2);
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Send("/runbook".to_string())
        );
    }

    #[test]
    fn slash_completion_tab_preserves_trailing_arguments_and_escape_dismisses() {
        let mut app = App::new(None);
        app.set_skill_catalog(test_skill_catalog());
        for character in "/rus extra".chars() {
            app.push_input(character);
        }
        for _ in 0..6 {
            app.move_input_left();
        }
        assert!(app.completion.is_some());

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Tab, KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(app.input(), "/rust-review extra");
        assert!(app.completion.is_none());

        let mut dismissed = App::new(None);
        dismissed.set_skill_catalog(test_skill_catalog());
        for character in "/r".chars() {
            dismissed.push_input(character);
        }
        assert_eq!(
            handle_key(&mut dismissed, key(KeyCode::Esc, KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(dismissed.input(), "/r");
        assert!(dismissed.completion.is_none());
    }

    #[test]
    fn exact_slash_skill_is_submitted_literally() {
        let mut app = App::new(None);
        app.set_skill_catalog(test_skill_catalog());
        for character in "/rust-review inspect this".chars() {
            app.push_input(character);
        }

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Send("/rust-review inspect this".to_string())
        );
        assert!(app.input().is_empty());
    }

    #[test]
    fn slash_invocation_auto_checks_only_known_invocable_skills() {
        let catalog = test_skill_catalog();
        let active = SkillSelection::none();

        let selected =
            skill_selection_for_invocation(&catalog, &active, "/rust-review inspect this")
                .expect("known invocable skill should be selected");
        assert!(selected.contains("rust-review"));
        assert!(skill_selection_for_invocation(&catalog, &selected, "/rust-review").is_none());
        assert!(skill_selection_for_invocation(&catalog, &active, "/internal-helper").is_none());
        assert!(skill_selection_for_invocation(&catalog, &active, "/unknown command").is_none());
    }

    #[test]
    fn unknown_and_non_invocable_slash_commands_are_ordinary_messages() {
        for prompt in ["/unknown context", "/internal-helper context"] {
            let mut app = App::new(None);
            app.set_skill_catalog(test_skill_catalog());
            for character in prompt.chars() {
                app.push_input(character);
            }

            assert_eq!(
                handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
                UiAction::Send(prompt.to_string())
            );
        }
    }

    #[test]
    fn skill_selection_status_and_new_conversation_reset_are_visible() {
        let mut app = App::new(None);
        let catalog = test_skill_catalog();
        app.set_skill_catalog(catalog.clone());
        app.set_skill_selection(SkillSelection::from_names(&catalog, ["rust-review"]));
        let lines = super::status_detail_lines(&app);
        assert!(lines
            .iter()
            .any(|line| line.to_string().contains("Skills: 1 enabled, 3 disabled")));

        app.reset_for_new_conversation();
        assert!(app.skill_selection().is_empty());
    }

    #[test]
    fn status_block_displays_the_selected_tool_count() {
        let mut app = App::new(None);
        app.set_toolset(Toolset::shell_only());
        let lines = super::status_detail_lines(&app);
        let expected = format!("Tools: 1 enabled, {} disabled", TOOL_COUNT - 1);
        assert!(lines
            .iter()
            .any(|line| line.to_string().contains(&expected)));
    }

    #[test]
    fn displayed_reasoning_uses_the_model_default_without_an_override() {
        let model = Model {
            id: "gpt-5".to_string(),
            default_reasoning_effort: Some("medium".to_string()),
            ..Model::default()
        };

        assert_eq!(
            displayed_reasoning_effort(std::slice::from_ref(&model), Some("gpt-5"), None)
                .as_deref(),
            Some("medium")
        );
        assert_eq!(
            displayed_reasoning_effort(&[model], Some("gpt-5"), Some("high")).as_deref(),
            Some("high")
        );
    }

    #[test]
    fn resumed_history_replaces_the_previous_transcript() {
        let mut app = App::new(None);
        app.add_user_message("old session".to_string());
        let events = vec![copilot_sdk::types::SessionEvent {
            id: "event-user".to_string(),
            timestamp: "2026-08-31T12:00:00Z".to_string(),
            parent_id: None,
            ephemeral: None,
            agent_id: None,
            debug_cli_received_at_ms: None,
            debug_ws_forwarded_at_ms: None,
            event_type: "user.message".to_string(),
            data: json!({ "content": "resumed session", "source": "user" }),
        }];

        app.replace_history(&events);

        assert_eq!(
            app.entries(),
            &[ChatEntry::User("resumed session".to_string())]
        );
    }

    #[test]
    fn new_conversation_reset_clears_transcript_state_and_keeps_preferences() {
        let mut app = App::new(Some("gpt-5".to_string()));
        app.set_reasoning_effort(Some("high".to_string()));
        app.set_toolset(Toolset::shell_only());
        app.show_internals = true;
        app.add_user_message("old session".to_string());
        app.push_input('x');
        app.set_usage_metrics(crate::events::UsageMetricsSnapshot {
            total_nano_aiu: Some(2.0),
            total_premium_request_cost: 1.0,
            total_user_requests: 1,
            total_api_duration_ms: 250,
            current_model: Some("gpt-5".to_string()),
        });
        app.set_fleet_active(true);
        app.set_todos(TodoSnapshot {
            rows: Vec::new(),
            dependencies: Vec::new(),
        });
        app.reconnecting = true;
        app.blocked = true;

        app.reset_for_new_conversation();

        assert!(app.entries().is_empty());
        assert!(app.pending_user_messages.is_empty());
        assert!(app.input().is_empty());
        assert_eq!(app.status().model.as_deref(), Some("gpt-5"));
        assert_eq!(app.status().reasoning_effort.as_deref(), Some("high"));
        assert!(app.status().usage_metrics.is_none());
        assert!(app.status().context_attribution.is_none());
        assert!(!app.status().busy);
        assert!(!app.modal_is_open());
        assert_eq!(app.toolset(), Toolset::shell_only());
        assert!(!app.fleet_active);
        assert!(app.todos.is_none());
        assert!(!app.reconnecting);
        assert!(!app.blocked);
        assert!(app.show_internals);
    }

    #[test]
    fn new_conversation_requires_an_idle_control_press() {
        let mut app = App::new(None);

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('n'), KeyEventKind::Release)),
            UiAction::None
        );
        assert_eq!(
            handle_key(&mut app, ctrl_key('n')),
            UiAction::NewConversation
        );

        app.status.busy = true;
        assert_eq!(handle_key(&mut app, ctrl_key('n')), UiAction::None);
        app.status.busy = false;

        app.set_reconnecting(true);
        assert_eq!(handle_key(&mut app, ctrl_key('n')), UiAction::None);
        app.set_reconnecting(false);

        app.blocked = true;
        assert_eq!(handle_key(&mut app, ctrl_key('n')), UiAction::None);
        app.blocked = false;

        app.open_tool_picker();
        assert_eq!(handle_key(&mut app, ctrl_key('n')), UiAction::None);
        app.close_picker();

        let (respond_to, _response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(crate::permissions::ApprovalRequest {
            category: crate::permissions::ApprovalCategory::Shell,
            tool_name: "bash".to_string(),
            details: "pwd".to_string(),
            preview: None,
            respond_to,
        });
        assert_eq!(handle_key(&mut app, ctrl_key('n')), UiAction::None);
    }

    #[test]
    fn live_user_event_reconciles_the_optimistic_message() {
        let mut app = App::new(None);
        app.add_user_message("Hi".to_string());

        app.apply(EventUpdate::UserMessage {
            content: "Hi".to_string(),
        });

        assert_eq!(app.entries(), &[ChatEntry::User("Hi".to_string())]);
    }

    #[test]
    fn submits_input_on_enter_and_ignores_key_release_events() {
        let mut app = App::new(None);
        app.push_input('h');
        app.push_input('i');

        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent {
                    code: KeyCode::Enter,
                    modifiers: KeyModifiers::NONE,
                    kind: KeyEventKind::Press,
                    state: crossterm::event::KeyEventState::NONE,
                }
            ),
            UiAction::Send("hi".to_string())
        );
        assert!(app.input().is_empty());

        app.push_input('x');
        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent {
                    code: KeyCode::Enter,
                    modifiers: KeyModifiers::NONE,
                    kind: KeyEventKind::Release,
                    state: crossterm::event::KeyEventState::NONE,
                }
            ),
            UiAction::None
        );
        assert_eq!(app.input(), "x");
    }

    #[test]
    fn fleet_requires_an_explicit_command() {
        let mut app = App::new(None);
        for character in "/fleet inspect the parser".chars() {
            app.push_input(character);
        }

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::StartFleet("inspect the parser".to_string())
        );

        for character in "Hi".chars() {
            app.push_input(character);
        }
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Send("Hi".to_string())
        );
    }

    #[tokio::test]
    async fn resolves_the_visible_approval_only_on_a_key_press() {
        let mut app = App::new(None);
        let (respond_to, response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(crate::permissions::ApprovalRequest {
            category: crate::permissions::ApprovalCategory::Shell,
            tool_name: "bash".to_string(),
            details: "cargo test".to_string(),
            preview: None,
            respond_to,
        });

        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent {
                    code: KeyCode::Char('y'),
                    modifiers: KeyModifiers::NONE,
                    kind: KeyEventKind::Release,
                    state: crossterm::event::KeyEventState::NONE,
                }
            ),
            UiAction::None
        );
        assert!(app.pending_approval().is_some());

        assert_eq!(
            handle_key(
                &mut app,
                KeyEvent {
                    code: KeyCode::Char('y'),
                    modifiers: KeyModifiers::NONE,
                    kind: KeyEventKind::Press,
                    state: crossterm::event::KeyEventState::NONE,
                }
            ),
            UiAction::Approval(crate::permissions::ApprovalDecision::ApproveOnce)
        );
        let request = app
            .resolve_approval(crate::permissions::ApprovalDecision::ApproveOnce)
            .expect("approval should still be queued");
        request
            .respond_to
            .send(crate::permissions::ApprovalDecision::ApproveOnce)
            .expect("test response receiver should still be open");
        assert_eq!(
            response.await.expect("approval response should arrive"),
            crate::permissions::ApprovalDecision::ApproveOnce
        );
        assert!(matches!(
            app.entries().last(),
            Some(ChatEntry::Approval {
                status: super::ApprovalStatus::ApprovedOnce,
                ..
            })
        ));
    }

    #[test]
    fn approval_picker_blocks_tool_replacement_and_busy_tool_apply_stays_guarded() {
        let mut app = App::new(None);
        let (respond_to, _response) = tokio::sync::oneshot::channel();
        app.enqueue_approval(crate::permissions::ApprovalRequest {
            category: crate::permissions::ApprovalCategory::Shell,
            tool_name: "bash".to_string(),
            details: "pwd".to_string(),
            preview: None,
            respond_to,
        });

        assert_eq!(handle_key(&mut app, ctrl_key('k')), UiAction::None);
        assert!(app.picker_is_open());
        assert_eq!(
            app.pending_approval()
                .expect("approval should remain at the front")
                .tool_name,
            "bash"
        );
        app.open_tool_picker();
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Approval(crate::permissions::ApprovalDecision::ApproveOnce)
        );
        let request = app
            .resolve_approval(crate::permissions::ApprovalDecision::ApproveOnce)
            .expect("approval should resolve from its own picker");
        let _ = request
            .respond_to
            .send(crate::permissions::ApprovalDecision::ApproveOnce);
        assert!(!app.picker_is_open());

        let mut busy = App::new(None);
        busy.status.busy = true;
        busy.open_tool_picker();
        assert!(matches!(
            handle_key(&mut busy, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::ApplyToolset(_)
        ));
        assert!(busy.toolset_change_is_blocked());
    }

    #[test]
    fn session_navigation_stays_local_and_picker_selection_emits_actions() {
        let mut app = App::new(None);
        app.set_sessions(vec![
            SessionMetadata {
                session_id: SessionId::from("session-1"),
                start_time: "2026-08-31T12:00:00Z".to_string(),
                modified_time: "2026-08-31T12:01:00Z".to_string(),
                summary: Some("first".to_string()),
                is_remote: false,
                client_name: None,
                last_client_name: None,
            },
            SessionMetadata {
                session_id: SessionId::from("session-2"),
                start_time: "2026-08-31T12:00:00Z".to_string(),
                modified_time: "2026-08-31T12:02:00Z".to_string(),
                summary: Some("second".to_string()),
                is_remote: false,
                client_name: None,
                last_client_name: None,
            },
        ]);

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(app.selected_item, 1);
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press)),
            UiAction::None
        );
        assert!(!app.modal_is_open());

        app.set_sessions(vec![SessionMetadata {
            session_id: SessionId::from("session-2"),
            start_time: "2026-08-31T12:00:00Z".to_string(),
            modified_time: "2026-08-31T12:02:00Z".to_string(),
            summary: Some("second".to_string()),
            is_remote: false,
            client_name: None,
            last_client_name: None,
        }]);
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Resume(SessionId::from("session-2"))
        );
        assert!(!app.modal_is_open());

        app.set_models(vec![Model {
            default_reasoning_effort: Some("low".to_string()),
            id: "gpt-5".to_string(),
            name: "GPT-5".to_string(),
            supported_context_tiers: Some(vec!["default".to_string(), "long_context".to_string()]),
            supported_reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
            ..Model::default()
        }]);
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Right, KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::SwitchModel(ModelSelection {
                model: "gpt-5".to_string(),
                reasoning_effort: Some("low".to_string()),
                context_tier: Some("default".to_string()),
            })
        );
    }

    #[test]
    fn session_resume_selection_has_no_picker_trace_before_history_replacement() {
        let mut app = App::new(None);
        app.set_sessions(vec![SessionMetadata {
            session_id: SessionId::from("session-1"),
            start_time: "2026-08-31T12:00:00Z".to_string(),
            modified_time: "2026-08-31T12:01:00Z".to_string(),
            summary: Some("first".to_string()),
            is_remote: false,
            client_name: None,
            last_client_name: None,
        }]);

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::Resume(SessionId::from("session-1"))
        );
        assert!(app.entries().is_empty());
    }

    #[test]
    fn model_picker_uses_only_arrow_keys_for_option_adjustment() {
        let mut app = App::new(None);
        app.set_models(vec![Model {
            id: "gpt-5".to_string(),
            name: "GPT-5".to_string(),
            supported_context_tiers: Some(vec!["default".to_string()]),
            supported_reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
            ..Model::default()
        }]);

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('r'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('c'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::SwitchModel(ModelSelection {
                model: "gpt-5".to_string(),
                reasoning_effort: None,
                context_tier: None,
            })
        );

        app.set_models(vec![Model {
            id: "gpt-5".to_string(),
            name: "GPT-5".to_string(),
            supported_context_tiers: Some(vec!["default".to_string()]),
            supported_reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
            ..Model::default()
        }]);
        handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Right, KeyEventKind::Press));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::SwitchModel(ModelSelection {
                reasoning_effort: Some(_),
                context_tier: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn model_picker_arrows_adjust_the_only_available_option_category() {
        for arrow in [KeyCode::Left, KeyCode::Right] {
            let mut app = App::new(None);
            app.set_models(vec![Model {
                id: "context-only".to_string(),
                name: "Context only".to_string(),
                supported_context_tiers: Some(vec!["long_context".to_string()]),
                ..Model::default()
            }]);
            handle_key(&mut app, key(arrow, KeyEventKind::Press));
            assert_eq!(
                handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
                UiAction::SwitchModel(ModelSelection {
                    model: "context-only".to_string(),
                    reasoning_effort: None,
                    context_tier: Some("long_context".to_string()),
                })
            );
        }
    }

    #[test]
    fn picker_cancellation_commits_a_truthful_local_outcome() {
        let mut app = App::new(Some("gpt-5".to_string()));
        app.set_reasoning_effort(Some("high".to_string()));
        app.set_models(vec![Model {
            id: "gpt-5".to_string(),
            name: "GPT-5".to_string(),
            ..Model::default()
        }]);

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press)),
            UiAction::None
        );
        assert!(matches!(
            app.entries().last(),
            Some(ChatEntry::LocalOutput(lines))
                if lines.iter().any(|line| line.spans.iter().any(|span| span.content.contains("Kept model as GPT-5 (reasoning: high)")))
        ));
    }

    #[test]
    fn model_selection_converts_supported_options_for_the_sdk() {
        let selection = ModelSelection {
            model: "gpt-5".to_string(),
            reasoning_effort: Some("high".to_string()),
            context_tier: Some("long_context".to_string()),
        };

        let options = selection
            .sdk_options()
            .expect("supported context tier should convert")
            .expect("selected options should be forwarded");

        assert_eq!(options.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(options.context_tier, Some(ContextTier::LongContext));

        let disabled = ModelSelection {
            model: "gpt-5".to_string(),
            reasoning_effort: Some("none".to_string()),
            context_tier: None,
        }
        .sdk_options()
        .expect("disabled reasoning should convert")
        .expect("disabled reasoning should be an explicit option");
        assert_eq!(disabled.reasoning_effort.as_deref(), Some("none"));
    }

    #[test]
    fn model_picker_formats_cost_and_context_metadata() {
        let model: Model = serde_json::from_value(json!({
            "billing": {
                "tokenPrices": {
                    "batchSize": 1000000,
                    "inputPrice": 250.0,
                    "outputPrice": 1500.0
                }
            },
            "capabilities": {
                "limits": { "max_context_window_tokens": 200000 }
            },
            "id": "gpt-5",
            "modelPickerPriceCategory": "high",
            "name": "GPT-5"
        }))
        .expect("model metadata should deserialize");

        assert_eq!(model_cost_label_for(&model, false), "$2.50 in / $15.00 out");
        assert_eq!(model_context_label(&model), "200,000");
        assert_eq!(
            model_picker_row_for(&model, false),
            "GPT-5                         $2.50 in / $15.00 out  200,000 tokens"
        );
    }

    #[test]
    fn model_picker_converts_ai_credits_per_batch_to_dollars_per_million_tokens() {
        let model: Model = serde_json::from_value(json!({
            "billing": {
                "tokenPrices": {
                    "batchSize": 1000000,
                    "inputPrice": 200.0,
                    "outputPrice": 1000.0
                }
            },
            "id": "claude-sonnet-5",
            "name": "Claude Sonnet 5",
            "capabilities": {}
        }))
        .expect("model pricing should deserialize");

        assert_eq!(model_cost_label_for(&model, false), "$2.00 in / $10.00 out");
    }

    #[test]
    fn local_model_rows_show_provider_tracked_cost_and_unknown_context() {
        let model = Model {
            id: "local/qwen:7b".to_string(),
            name: "local/qwen:7b".to_string(),
            ..Model::default()
        };
        let mut app = App::new(Some(model.id.clone()));
        app.set_local_model_ids(vec![model.id.clone()]);
        app.set_models(vec![model.clone()]);

        assert_eq!(model_cost_label_for(&model, true), "local");
        assert_eq!(model_context_label(&model), "unknown");
        assert!(model_picker_row_for(&model, true).contains("local"));

        let mut terminal = Terminal::new(TestBackend::new(100, 12)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("model picker should render");
        let rendered = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rendered.iter().any(|line| line.contains("local")));
        assert!(rendered.iter().any(|line| line.contains("unknown tokens")));
        assert!(!rendered.iter().any(|line| line.contains('┌')));

        handle_key(&mut app, key(KeyCode::Left, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Right, KeyEventKind::Press));
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::SwitchModel(ModelSelection {
                model: "local/qwen:7b".to_string(),
                reasoning_effort: None,
                context_tier: None,
            })
        );
    }

    #[test]
    fn model_picker_opens_on_the_active_model() {
        let mut app = App::new(Some("gpt-5".to_string()));
        app.set_models(vec![
            Model {
                id: "auto".to_string(),
                name: "Auto".to_string(),
                ..Default::default()
            },
            Model {
                id: "gpt-5".to_string(),
                name: "GPT-5".to_string(),
                supported_reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
                supported_context_tiers: Some(vec!["default".to_string()]),
                ..Default::default()
            },
        ]);

        assert_eq!(app.selected_item, 1);
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("model picker should render");
        let rendered = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rendered.iter().any(|line| line.contains("GPT-5")));
    }

    #[test]
    fn model_picker_keeps_rows_compact_at_a_typical_terminal_size() {
        let mut app = App::new(Some("gpt-5".to_string()));
        app.set_models(vec![
            serde_json::from_value(json!({
                "billing": { "multiplier": 0.0 },
                "capabilities": { "limits": { "max_context_window_tokens": 128000 } },
                "id": "auto",
                "name": "Auto"
            }))
            .expect("auto model metadata"),
            serde_json::from_value(json!({
                "billing": { "multiplier": 1.0 },
                "capabilities": { "limits": { "max_context_window_tokens": 200000 } },
                "id": "gpt-5",
                "name": "GPT-5",
                "supportedReasoningEfforts": ["low", "high"],
                "supportedContextTiers": ["default"]
            }))
            .expect("gpt-5 model metadata"),
        ]);
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("picker should render");

        let buffer = terminal.backend().buffer();
        let rendered = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rendered.iter().any(|line| line.contains("Auto")));
        assert!(rendered.iter().any(|line| line.contains("GPT-5")));
        assert!(rendered.iter().any(|line| line.contains("128,000 tokens")));
        assert!(rendered.iter().any(|line| line.contains("200,000 tokens")));
        assert!(!rendered
            .iter()
            .skip(STARTUP_ART_ROWS)
            .any(|line| line.contains('┌')));
    }

    #[test]
    fn usage_key_requests_a_usage_refresh() {
        let mut app = App::new(None);

        assert_eq!(handle_key(&mut app, ctrl_key('u')), UiAction::LoadUsage);
    }

    #[test]
    fn exact_status_and_context_commands_are_local_actions() {
        let mut status = App::new(None);
        for character in "/status".chars() {
            status.push_input(character);
        }
        assert_eq!(
            handle_key(&mut status, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::LoadStatus
        );

        let mut usage = App::new(None);
        for character in "/context".chars() {
            usage.push_input(character);
        }
        assert_eq!(
            handle_key(&mut usage, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::LoadUsageCommand
        );
    }

    #[test]
    fn local_commands_reject_extra_arguments_without_becoming_sdk_prompts() {
        for (input, command) in [("/status extra", "/status"), ("/context\tmore", "/context")] {
            let mut app = App::new(None);
            for character in input.chars() {
                app.push_input(character);
            }

            assert_eq!(
                handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
                UiAction::LocalCommandError(if command == "/context" {
                    "Use /context or /context all.".into()
                } else {
                    format!("{command} does not accept arguments. Use {command} without arguments.")
                })
            );
        }
    }

    #[test]
    fn status_lines_use_full_identity_and_colored_count_fields() {
        let mut app = App::new_with_working_directory(
            Some("gpt-5".to_string()),
            Path::new("C:\\dev\\picopilot"),
        );
        app.set_session_id("session-123");
        app.set_toolset(crate::toolset::Toolset::shell_only());
        app.set_skill_catalog(long_skill_catalog(3));
        app.set_skill_selection(SkillSelection::from_names(&app.skill_catalog, ["skill-0"]));

        let lines = super::status_detail_lines(&app);
        let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();

        assert_eq!(
            rendered[0],
            format!("Version: {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(rendered[1], "Session ID: session-123");
        assert_eq!(rendered[2], "cwd: C:\\dev\\picopilot");
        assert_eq!(rendered[3], "");
        assert_eq!(rendered[4], "Model: gpt-5");
        assert!(rendered[5].contains("Tools: "));
        assert!(rendered[5].contains("· /tools"));
        assert_eq!(rendered[6], "Skills: 1 enabled, 2 disabled · /skills");
        assert!(!rendered.iter().any(|line| line.contains("reasoning")));
        assert!(!rendered.iter().any(|line| line.contains("cost")));
        assert!(lines[5].spans.iter().any(|span| {
            span.content.contains("enabled") && span.style.fg == Some(palette::SUCCESS)
        }));
        assert!(lines[5].spans.iter().any(|span| {
            span.content.contains("disabled") && span.style.fg == Some(palette::INACTIVE)
        }));
    }

    #[test]
    fn empty_local_output_keeps_the_dim_five_cell_gutter() {
        let lines = super::local_output_lines(&[]);

        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), "  ⎿  (no content)");
        assert_eq!(lines[0].spans[0].content, "  ⎿  ");
        assert_eq!(lines[0].spans[0].style.fg, Some(palette::INACTIVE));
        assert!(lines[0].spans[0].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(lines[0].spans[1].style.fg, Some(palette::INACTIVE));
    }

    #[test]
    fn context_warning_uses_the_twenty_thousand_token_threshold_and_safe_rounding() {
        let mut app = App::new(None);

        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 79_999,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        assert_eq!(super::context_warning_text(&app), None);

        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 80_000,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        assert_eq!(
            super::context_warning_text(&app).as_deref(),
            Some("20% until auto-compact")
        );

        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 150_001,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        assert_eq!(
            super::context_warning_text(&app).as_deref(),
            Some("0% until auto-compact")
        );

        for token_limit in [0, -1] {
            app.apply(EventUpdate::Usage(UsageSnapshot {
                current_tokens: token_limit,
                token_limit,
                messages: 0,
                conversation_tokens: None,
                system_tokens: None,
                tool_definitions_tokens: None,
            }));
            assert_eq!(super::context_warning_text(&app), None);
        }
    }

    #[test]
    fn footer_shows_live_sdk_tokens_and_selected_model_context_limit() {
        let mut app = post_startup_app(Some("gpt-5".to_string()));
        app.preload_models(vec![
            serde_json::from_value(json!({
                "id": "gpt-5",
                "name": "GPT-5",
                "capabilities": { "limits": { "max_context_window_tokens": 200000 } }
            }))
            .unwrap(),
            serde_json::from_value(json!({
                "id": "small",
                "name": "Small",
                "capabilities": { "limits": { "max_context_window_tokens": 64000 } }
            }))
            .unwrap(),
        ]);
        app.set_reasoning_effort(Some("high".to_string()));
        let rows = rendered_rows(&app, 100, 14);
        assert!(rows
            .iter()
            .any(|row| row.ends_with("Context: ?.?K/ 200K | gpt-5 - high  ")));

        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 12_345,
            token_limit: 180_000,
            messages: 1,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        let rows = rendered_rows(&app, 100, 14);
        assert!(rows
            .iter()
            .any(|row| row.ends_with("Context: 12.3K/ 180K | gpt-5 - high  ")));

        app.apply(EventUpdate::ModelChanged {
            model: "small".to_string(),
        });
        app.set_reasoning_effort(None);
        let rows = rendered_rows(&app, 100, 14);
        assert!(rows
            .iter()
            .any(|row| row.ends_with("Context: ?.?K/ 64K | small - model default  ")));
        assert!(!rows.iter().any(|row| row.contains("12.3K")));
    }

    #[test]
    fn footer_uses_live_limit_for_models_without_catalog_limits_and_stays_visible_while_typing() {
        let mut app = post_startup_app(Some("local/model".to_string()));
        app.preload_models(vec![Model {
            id: "local/model".to_string(),
            ..Model::default()
        }]);
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 1_550,
            token_limit: 32_768,
            messages: 1,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        app.push_input('h');
        let rows = rendered_rows(&app, 100, 14);
        assert!(rows
            .iter()
            .any(|row| row.ends_with("Context: 1.6K/ 32.768K | local/model - model default  ")));
    }

    #[test]
    fn switching_context_tier_clears_usage_even_when_model_id_is_unchanged() {
        let mut app = post_startup_app(Some("gpt-5".to_string()));
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 12_345,
            token_limit: 100_000,
            messages: 1,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        // The successful SwitchModel path calls this even for the same model ID.
        app.clear_context_usage();
        app.apply(EventUpdate::ModelChanged {
            model: "gpt-5".to_string(),
        });
        assert_eq!(
            super::context_footer_text(&app),
            "Context: ?.?K/ ?K | gpt-5 - model default"
        );
    }

    #[test]
    fn narrow_footer_stacks_hint_and_context_without_collision() {
        let app = post_startup_app(Some("gpt-5".to_string()));
        let rows = rendered_rows(&app, 40, 14);
        let hint = rows
            .iter()
            .position(|row| row.contains("/ for commands"))
            .unwrap();
        assert!(rows[hint + 1].contains("Context:"));
        assert!(!rows[hint].contains("Context:"));
    }

    #[test]
    fn startup_keeps_artwork_and_original_prompt_budget_until_dismissed() {
        let mut app = App::new(Some("gpt-5".to_string()));
        let startup = rendered_rows(&app, 70, 22);
        assert!(startup.iter().any(|row| row.contains("PICOPILOT.EXE")));
        assert!(startup.iter().any(|row| row.contains("/ for commands")));
        assert!(!startup.iter().any(|row| row.contains("Context: ?.?K/")));

        app.dismiss_startup_surface();
        let conversation = rendered_rows(&app, 70, 22);
        assert!(conversation
            .iter()
            .any(|row| row.contains("Context: ?.?K/")));
    }

    #[test]
    fn live_startup_draw_preserves_ascii_logo_in_inline_viewport() {
        let app = App::new(Some("gpt-5".to_string()));
        let mut screen = ScreenModel::default();
        let mut terminal =
            Terminal::with_options(TestBackend::new(80, 24), terminal_options()).unwrap();
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .unwrap();
        let rows = terminal_rows(&terminal);
        assert!(rows.iter().any(|row| row.contains("PICOPILOT.EXE")));
        assert!(rows.iter().any(|row| row.contains("██████╗")));
    }

    #[test]
    fn live_startup_draw_keeps_logo_on_76_by_20_terminal() {
        let app = App::new(Some("gpt-5".to_string()));
        let mut screen = ScreenModel::default();
        let mut terminal =
            Terminal::with_options(TestBackend::new(76, 20), terminal_options()).unwrap();
        terminal
            .draw(|frame| super::draw_with_screen(frame, &app, &mut screen, 0))
            .unwrap();
        let rows = terminal_rows(&terminal);
        assert!(rows.iter().any(|row| row.contains("PICOPILOT.EXE")));
        assert!(rows.iter().any(|row| row.contains("██████╗")));
        assert!(rows.iter().any(|row| row.contains("/ for commands")));
        assert!(!rows.iter().any(|row| row.contains("Context:")));
    }

    #[test]
    fn compaction_suppresses_warning_until_the_next_user_turn() {
        let mut app = App::new(None);
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 90_000,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        let context = |compactions| ContextAttributionSnapshot {
            model_id: "gpt-5".to_string(),
            total_tokens: 90_000,
            prompt_token_limit: 100_000,
            categories: Vec::new(),
            compactions,
        };
        let metrics = UsageMetricsSnapshot {
            total_nano_aiu: None,
            total_premium_request_cost: 0.0,
            total_user_requests: 0,
            total_api_duration_ms: 0,
            current_model: Some("gpt-5".to_string()),
        };

        app.set_usage_snapshot(metrics.clone(), Some(context(1)));
        assert_eq!(
            super::context_warning_text(&app).as_deref(),
            Some("10% until auto-compact")
        );
        app.set_usage_snapshot(metrics.clone(), Some(context(2)));
        assert_eq!(super::context_warning_text(&app), None);
        app.set_usage_snapshot(metrics, Some(context(2)));
        assert_eq!(super::context_warning_text(&app), None);

        app.add_user_message("next turn".to_string());
        assert_eq!(
            super::context_warning_text(&app).as_deref(),
            Some("10% until auto-compact")
        );
    }

    fn app_with_context_warning() -> App {
        let mut app = post_startup_app(None);
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 90_000,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        app
    }

    #[test]
    fn context_warning_shares_live_meter_row_wide_and_narrow() {
        let wide_rows = rendered_rows(&app_with_context_warning(), 100, 14);
        let wide_warning = wide_rows
            .iter()
            .find(|row| row.contains("10% until auto-compact"))
            .expect("wide warning should render");
        assert!(wide_warning.ends_with("90.0%"));
        assert!(wide_rows
            .iter()
            .any(|row| row.contains("Context: 90.0K/ 100K | auto - model default")));

        let narrow_rows = rendered_rows(&app_with_context_warning(), 60, 14);
        let narrow_warning_index = narrow_rows
            .iter()
            .position(|row| row.contains("10% until auto-compact"))
            .expect("narrow warning should render");
        assert!(narrow_warning_index > 0);
        assert!(narrow_rows[narrow_warning_index].ends_with("90.0%"));
        assert!(narrow_rows[narrow_warning_index + 1].contains("Context: 90.0K/ 100K"));
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(
            super::base64("héllo wörld".as_bytes()),
            "aMOpbGxvIHfDtnJsZA=="
        );
    }

    #[test]
    fn up_and_down_recall_submitted_prompts() {
        let mut app = App::new(None);
        for prompt in ["first", "second"] {
            for character in prompt.chars() {
                app.push_input(character);
            }
            app.take_input();
        }
        app.push_input('x');
        app.take_input();
        app.move_input_up();
        assert_eq!(app.input(), "x");
        app.move_input_up();
        assert_eq!(app.input(), "second");
        app.move_input_up();
        app.move_input_up();
        assert_eq!(app.input(), "first");
        app.move_input_down();
        assert_eq!(app.input(), "second");
        app.move_input_down();
        app.move_input_down();
        assert_eq!(app.input(), "");
    }

    #[test]
    fn context_warning_is_retained_with_completion_and_picker_when_it_fits() {
        let mut completion = app_with_context_warning();
        completion.push_input('/');
        let completion_rows = rendered_rows(&completion, 100, 14);
        assert!(completion_rows.iter().any(|row| row.contains("/agent")));
        assert!(completion_rows
            .iter()
            .any(|row| row.contains("until auto-compact")));

        let mut picker = app_with_context_warning();
        picker.open_tool_picker();
        let picker_rows = rendered_rows(&picker, 100, 14);
        assert!(picker_rows
            .iter()
            .any(|row| row.contains("until auto-compact")));
    }

    #[test]
    fn narrow_footer_retains_fitting_warning_without_reducing_input_minimum() {
        let app = app_with_context_warning();
        let layout = super::prompt_layout(&app, ratatui::layout::Rect::new(0, 0, 60, 8));

        assert_eq!(layout.input_rows, 3);
        assert_eq!(layout.footer_rows, 1);
        let rows = rendered_rows(&app, 60, 8);
        assert!(rows.iter().any(|row| row.contains("until auto-compact")));
    }

    #[test]
    fn usage_metrics_open_context_without_a_picker() {
        let mut app = App::new(None);
        app.set_usage(
            crate::events::UsageMetricsSnapshot {
                total_nano_aiu: Some(3.5),
                total_premium_request_cost: 2.0,
                total_user_requests: 4,
                total_api_duration_ms: 1250,
                current_model: Some("gpt-5".to_string()),
            },
            None,
        );

        assert!(!app.modal_is_open());
        assert_eq!(
            app.status()
                .usage_metrics
                .as_ref()
                .and_then(|metrics| metrics.total_nano_aiu),
            Some(3.5)
        );
        assert_eq!(handle_key(&mut app, ctrl_key('u')), UiAction::LoadUsage);
        assert!(!app.modal_is_open());
    }

    #[test]
    fn context_usage_updates_in_place_without_transcript_entries() {
        let mut app = App::new(None);
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 12_345,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        app.set_usage(
            UsageMetricsSnapshot {
                total_nano_aiu: Some(3.5),
                total_premium_request_cost: 2.0,
                total_user_requests: 4,
                total_api_duration_ms: 1250,
                current_model: Some("gpt-5".to_string()),
            },
            None,
        );

        assert!(app.entries().is_empty());
        assert!(rendered_rows(&app, 100, 35)
            .iter()
            .any(|row| row.contains("Requests: 4")));

        app.set_usage_metrics(UsageMetricsSnapshot {
            total_nano_aiu: Some(9.0),
            total_premium_request_cost: 4.0,
            total_user_requests: 8,
            total_api_duration_ms: 2500,
            current_model: Some("gpt-5".to_string()),
        });
        assert!(app.entries().is_empty());
        assert!(rendered_rows(&app, 100, 35)
            .iter()
            .any(|row| row.contains("Requests: 8")));
    }

    #[test]
    fn context_retains_session_metrics_and_compaction_count() {
        let mut app = App::new(None);
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: 12_345,
            token_limit: 100_000,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        app.set_usage_snapshot(
            UsageMetricsSnapshot {
                total_nano_aiu: Some(3.5),
                total_premium_request_cost: 2.0,
                total_user_requests: 4,
                total_api_duration_ms: 1250,
                current_model: Some("gpt-5".to_string()),
            },
            Some(ContextAttributionSnapshot {
                model_id: "gpt-5".to_string(),
                total_tokens: 12_345,
                prompt_token_limit: 100_000,
                categories: vec![ContextCategorySnapshot {
                    label: "Messages".to_string(),
                    tokens: 12_345,
                }],
                compactions: 0,
            }),
        );

        app.dismiss_startup_surface();
        app.show_context = true;
        let rendered = rendered_rows(&app, 120, 35);

        assert!(rendered.iter().any(|line| line.contains("Session cost:")));
        assert!(rendered
            .iter()
            .any(|line| line.contains("12,345/100,000 tokens")));
        assert!(rendered.iter().any(|line| line.contains("Context Usage")));
        assert!(rendered.iter().any(|line| line.contains("Compactions: 0")));
    }

    #[test]
    fn status_cost_updates_without_opening_a_picker() {
        let mut app = App::new(None);

        app.set_usage_metrics(crate::events::UsageMetricsSnapshot {
            total_nano_aiu: Some(7.25),
            total_premium_request_cost: 0.0,
            total_user_requests: 2,
            total_api_duration_ms: 500,
            current_model: Some("gpt-5".to_string()),
        });

        assert_eq!(
            app.status()
                .usage_metrics
                .as_ref()
                .and_then(|metrics| metrics.total_nano_aiu),
            Some(7.25)
        );
        assert!(!app.modal_is_open());
    }

    #[test]
    fn formats_nano_aiu_as_readable_aiu() {
        let metrics = crate::events::UsageMetricsSnapshot {
            total_nano_aiu: Some(8_063_475_000.0),
            total_premium_request_cost: 0.0,
            total_user_requests: 1,
            total_api_duration_ms: 100,
            current_model: Some("gpt-5".to_string()),
        };

        assert_eq!(super::format_cost(&metrics), "8.063 AIU");
    }

    #[test]
    fn todo_visibility_is_only_available_for_an_active_fleet() {
        let mut app = App::new(None);

        assert_eq!(handle_key(&mut app, ctrl_key('t')), UiAction::None);
        assert!(app.input().is_empty());

        app.set_fleet_active(true);
        assert_eq!(handle_key(&mut app, ctrl_key('t')), UiAction::LoadTodos);

        app.set_todos(TodoSnapshot {
            rows: vec![TodoRowSnapshot {
                id: "todo-1".to_string(),
                title: "Inspect the transport".to_string(),
                description: String::new(),
                status: "in_progress".to_string(),
            }],
            dependencies: vec![TodoDependencySnapshot {
                todo_id: "todo-1".to_string(),
                depends_on: "todo-0".to_string(),
            }],
        });
        assert!(!app.modal_is_open());

        app.apply(EventUpdate::TodosChanged);
        assert!(app.take_todo_refresh_request());
        assert!(!app.take_todo_refresh_request());

        assert_eq!(handle_key(&mut app, ctrl_key('t')), UiAction::None);
        assert!(!app.show_todos);
    }

    #[test]
    fn main_window_commands_require_control_and_plain_letters_remain_input() {
        let mut app = App::new(None);
        for character in "quantum".chars() {
            assert_eq!(
                handle_key(&mut app, key(KeyCode::Char(character), KeyEventKind::Press)),
                UiAction::None
            );
        }
        assert_eq!(app.input(), "quantum");

        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('n'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(app.input(), "quantumn");
        assert_eq!(
            handle_key(&mut app, ctrl_key('n')),
            UiAction::NewConversation
        );
        assert_eq!(handle_key(&mut app, ctrl_key('o')), UiAction::None);
        assert!(app.transcript_expanded());
        assert_eq!(handle_key(&mut app, ctrl_key('p')), UiAction::LoadModels);
        assert_eq!(handle_key(&mut app, ctrl_key('u')), UiAction::LoadUsage);
        assert_eq!(handle_key(&mut app, ctrl_key('x')), UiAction::Quit);
        assert_eq!(app.input(), "quantumn");
    }

    #[test]
    fn ctrl_o_toggles_transcript_expansion_and_resume_is_a_local_command() {
        let mut app = App::new(None);

        assert_eq!(handle_key(&mut app, ctrl_key('o')), UiAction::None);
        assert!(app.transcript_expanded());
        assert_eq!(handle_key(&mut app, ctrl_key('o')), UiAction::None);
        assert!(!app.transcript_expanded());

        for character in "/resume".chars() {
            handle_key(&mut app, key(KeyCode::Char(character), KeyEventKind::Press));
        }
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::LoadSessions
        );
        assert!(app.entries().is_empty());
        assert!(!app.spinner_visible());
    }

    #[test]
    fn main_window_renders_a_borderless_transcript_and_prompt_footer() {
        let app = post_startup_app(None);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("test terminal");

        terminal
            .draw(|frame| draw(frame, &app))
            .expect("main window should render");

        let buffer = terminal.backend().buffer();
        let row = |y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(row(29).starts_with("  / for commands"));
        assert!(!row(29).contains("^N"));
        assert!(!row(1).contains('┌'));
        assert!(!row(1).contains('│'));
    }

    #[tokio::test]
    async fn fleet_start_owns_the_prompt_when_supported() {
        let path = send_with_fleet_fallback(
            "parallelize this".to_string(),
            |request| async move {
                assert_eq!(request.prompt.as_deref(), Some("parallelize this"));
                Ok::<_, String>(FleetStartResult { started: true })
            },
            |_prompt| async { panic!("single-agent fallback should not send") },
            |_error: &String| false,
        )
        .await
        .expect("Fleet start should succeed");

        assert_eq!(path, SendPath::Fleet);
    }

    #[tokio::test]
    async fn fleet_start_falls_back_to_one_single_agent_delegation() {
        let path = send_with_fleet_fallback(
            "inspect this".to_string(),
            |_request| async { Ok::<_, String>(FleetStartResult { started: false }) },
            |prompt| async move {
                assert_eq!(prompt, "inspect this");
                Ok::<_, String>(())
            },
            |_error: &String| false,
        )
        .await
        .expect("single-agent fallback should succeed");

        assert_eq!(path, SendPath::Single);
    }

    #[tokio::test]
    async fn fleet_start_errors_are_silently_fallbacked() {
        let path = send_with_fleet_fallback(
            "repair this".to_string(),
            |_request| async { Err::<FleetStartResult, _>("unsupported".to_string()) },
            |prompt| async move {
                assert_eq!(prompt, "repair this");
                Ok::<_, String>(())
            },
            |_error: &String| false,
        )
        .await
        .expect("single-agent fallback should handle a Fleet error");

        assert_eq!(path, SendPath::Single);
    }

    #[tokio::test]
    async fn fleet_transport_errors_are_not_retried_as_single_agent_prompts() {
        let result = send_with_fleet_fallback(
            "inspect this".to_string(),
            |_request| async { Err::<FleetStartResult, _>("transport".to_string()) },
            |_prompt| async { panic!("a transport failure must not duplicate the prompt") },
            |error: &String| error == "transport",
        )
        .await;

        assert_eq!(result, Err("transport".to_string()));
    }

    #[test]
    fn reconnecting_hijacks_input_and_marks_in_flight_tools_unknown() {
        let mut app = App::new(None);
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: "tool-1".to_string(),
            tool_name: "edit".to_string(),
            arguments: None,
            agent_id: None,
        });
        app.set_reconnecting(true);

        app.push_input('x');
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('y'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(app.input(), "x");
        app.mark_in_flight_tools_unknown();
        assert!(matches!(
            app.entries().first(),
            Some(ChatEntry::Tool {
                unknown: true,
                success: None,
                ..
            })
        ));

        app.apply(EventUpdate::ToolCompleted {
            tool_call_id: "tool-1".to_string(),
            success: true,
            message: None,
            shell_completion: None,
            agent_id: None,
        });
        assert!(matches!(
            app.entries().first(),
            Some(ChatEntry::Tool {
                unknown: false,
                success: Some(true),
                ..
            })
        ));
    }

    #[test]
    fn blocking_error_ends_input_but_leaves_the_final_message_visible() {
        let mut app = App::new(None);
        app.add_user_message("keep working".to_string());

        app.apply(EventUpdate::Banner {
            severity: crate::events::BannerSeverity::BlockingError,
            message: "quota exhausted".to_string(),
            url: None,
        });

        assert!(!app.status().busy);
        assert!(matches!(
            app.entries().last(),
            Some(ChatEntry::Banner {
                severity: crate::events::BannerSeverity::BlockingError,
                message,
                ..
            }) if message == "quota exhausted"
        ));
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('x'), KeyEventKind::Press)),
            UiAction::None
        );
        assert!(app.input().is_empty());
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Char('q'), KeyEventKind::Press)),
            UiAction::None
        );
        assert_eq!(handle_key(&mut app, ctrl_key('x')), UiAction::Quit);
    }

    #[test]
    fn agent_command_opens_picker_and_selects_invocable_agents() {
        let mut app = App::default();
        for character in "/agent".chars() {
            handle_key(&mut app, key(KeyCode::Char(character), KeyEventKind::Press));
        }
        assert_eq!(
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press)),
            UiAction::LoadAgents
        );
        app.set_agents(
            vec![
                AgentInfo {
                    id: "helper".into(),
                    name: "helper".into(),
                    display_name: "Helper".into(),
                    user_invocable: Some(true),
                    ..Default::default()
                },
                AgentInfo {
                    id: "hidden".into(),
                    name: "hidden".into(),
                    user_invocable: Some(false),
                    ..Default::default()
                },
            ],
            None,
        );
        assert_eq!(picker_item_count(&app), 2);
        assert_eq!(app.choose_selected(), UiAction::SelectAgent(None));
        app.set_agents(
            vec![AgentInfo {
                id: "helper".into(),
                name: "helper".into(),
                ..Default::default()
            }],
            None,
        );
        app.move_selection(1);
        assert_eq!(
            app.choose_selected(),
            UiAction::SelectAgent(Some("helper".into()))
        );
    }

    fn key(code: KeyCode, kind: KeyEventKind) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn key_with_modifiers(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn ctrl_key(character: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(character),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }
}
