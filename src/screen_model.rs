use std::collections::HashSet;
use std::fmt;
use std::io::{self, Write};

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;
use ratatui::backend::Backend;
use ratatui::buffer::Buffer;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::{Paragraph, Widget};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};

use crate::ansi::parse_sanitized_ansi;
use crate::events::ShellCompletion;
use crate::file_diff::{build_file_diff, parse_unified_diff, DiffRow, DiffRowKind, FileDiff};
use crate::markdown::assistant_markdown_lines_for_widths;
use crate::palette;
use crate::tool_rendering::{
    file_edit_source, is_patch_tool, is_read_tool, is_silent_shell_command, tool_header_name,
    tool_summary, tool_user_facing_name,
};
pub use crate::tool_rendering::{
    ToolCallState, ToolHeaderPayload, ToolPlatform, ToolProgressKind, ToolProgressPayload,
    ToolResultPayload, ToolResultState,
};
use crate::transcript_wrap::{wrap_lines, WrapSpec};
use unicode_width::UnicodeWidthStr;

pub const FIXED_LIVE_REGION_HEIGHT: u16 = 22;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEntryKind {
    User,
    Assistant,
    AssistantNested,
    Bash,
    Tool,
    ToolNested,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    pub is_windows: bool,
    pub wt_session: bool,
}

impl Default for Platform {
    fn default() -> Self {
        Self::current()
    }
}

impl Platform {
    pub fn current() -> Self {
        Self {
            is_windows: cfg!(windows),
            wt_session: std::env::var_os("WT_SESSION").is_some(),
        }
    }
}

pub fn live_preview_enabled(kind: LiveEntryKind, platform: Platform) -> bool {
    match kind {
        LiveEntryKind::Assistant | LiveEntryKind::AssistantNested => {
            !platform.is_windows && !platform.wt_session
        }
        LiveEntryKind::User
        | LiveEntryKind::Bash
        | LiveEntryKind::Tool
        | LiveEntryKind::ToolNested
        | LiveEntryKind::Other => true,
    }
}

pub fn terminal_options() -> TerminalOptions {
    TerminalOptions {
        viewport: Viewport::Inline(FIXED_LIVE_REGION_HEIGHT),
    }
}

pub fn enter_main_screen<W: Write>(writer: &mut W) -> io::Result<()> {
    execute!(writer, EnableBracketedPaste)
}

pub fn restore_main_screen<W: Write>(writer: &mut W) -> io::Result<()> {
    execute!(writer, DisableBracketedPaste)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenModelError {
    DuplicateLiveEntry(String),
    AlreadyCommitted(String),
}

impl fmt::Display for ScreenModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateLiveEntry(id) => write!(formatter, "live entry '{id}' already exists"),
            Self::AlreadyCommitted(id) => write!(formatter, "entry '{id}' is already committed"),
        }
    }
}

impl std::error::Error for ScreenModelError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedEntry {
    id: TranscriptEntryId,
    kind: LiveEntryKind,
    payload: TranscriptPayload,
    height: u16,
}

impl CommittedEntry {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn kind(&self) -> LiveEntryKind {
        self.kind
    }

    pub fn payload(&self) -> &TranscriptPayload {
        &self.payload
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveEntry {
    id: TranscriptEntryId,
    kind: LiveEntryKind,
    payload: TranscriptPayload,
    completed: bool,
    revision: u64,
    cached_render: Option<CachedRender>,
}

impl LiveEntry {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn kind(&self) -> LiveEntryKind {
        self.kind
    }

    pub fn lines(&self) -> &[Line<'static>] {
        match &self.payload {
            TranscriptPayload::PreRendered(lines) => lines,
            TranscriptPayload::AssistantMarkdown(_)
            | TranscriptPayload::Reasoning { .. }
            | TranscriptPayload::Notice { .. }
            | TranscriptPayload::Subagent(_)
            | TranscriptPayload::AgentLaunch(_)
            | TranscriptPayload::ToolHeader(_)
            | TranscriptPayload::ToolProgress(_)
            | TranscriptPayload::ToolResult(_) => &[],
        }
    }

    pub fn payload(&self) -> &TranscriptPayload {
        &self.payload
    }

    pub fn completed(&self) -> bool {
        self.completed
    }
}

pub type TranscriptEntryId = String;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptPayload {
    PreRendered(Vec<Line<'static>>),
    AssistantMarkdown(String),
    Reasoning { content: String, expanded: bool },
    Notice { kind: NoticeKind, content: String },
    Subagent(SubagentPayload),
    AgentLaunch(AgentLaunchPayload),
    ToolHeader(ToolHeaderPayload),
    ToolProgress(ToolProgressPayload),
    ToolResult(ToolResultPayload),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Diagnostic,
    Warning,
    Error,
    Approval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentPayload {
    pub tool_call_id: String,
    pub description: String,
    pub state: ToolCallState,
    pub error: Option<String>,
    pub duration_ms: Option<i64>,
    pub total_tool_calls: Option<i64>,
    pub total_tokens: Option<i64>,
    pub agent_id: Option<String>,
}

/// A batch of subagents launched through consecutive `task` tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLaunchPayload {
    pub agents: Vec<LaunchedAgentPayload>,
    pub expanded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedAgentPayload {
    pub agent: String,
    pub description: String,
    pub prompt: String,
    pub state: ToolCallState,
    pub error: Option<String>,
    pub response: Option<String>,
    pub duration_ms: Option<i64>,
    pub total_tool_calls: Option<i64>,
    pub total_tokens: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedRender {
    revision: u64,
    width: usize,
    animation_phase: u64,
    verbose: bool,
    lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenEntry {
    id: TranscriptEntryId,
    kind: LiveEntryKind,
    payload: TranscriptPayload,
    completed: bool,
}

impl ScreenEntry {
    pub fn new(
        id: impl Into<String>,
        kind: LiveEntryKind,
        lines: Vec<Line<'static>>,
        completed: bool,
    ) -> Self {
        Self::with_payload(
            id,
            kind,
            TranscriptPayload::PreRendered(non_empty_lines(lines)),
            completed,
        )
    }

    pub fn with_payload(
        id: impl Into<String>,
        kind: LiveEntryKind,
        payload: TranscriptPayload,
        completed: bool,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            payload,
            completed,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn kind(&self) -> LiveEntryKind {
        self.kind
    }

    pub fn lines(&self) -> &[Line<'static>] {
        match &self.payload {
            TranscriptPayload::PreRendered(lines) => lines,
            TranscriptPayload::AssistantMarkdown(_)
            | TranscriptPayload::Reasoning { .. }
            | TranscriptPayload::Notice { .. }
            | TranscriptPayload::Subagent(_)
            | TranscriptPayload::AgentLaunch(_)
            | TranscriptPayload::ToolHeader(_)
            | TranscriptPayload::ToolProgress(_)
            | TranscriptPayload::ToolResult(_) => &[],
        }
    }

    pub fn payload(&self) -> &TranscriptPayload {
        &self.payload
    }

    pub fn completed(&self) -> bool {
        self.completed
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum ScreenChange {
    Reset,
    Upsert(ScreenEntry),
    Remove(TranscriptEntryId),
}

#[derive(Debug, Default)]
pub struct ScreenModel {
    committed: Vec<CommittedEntry>,
    committed_ids: HashSet<TranscriptEntryId>,
    live: Vec<LiveEntry>,
    verbose: bool,
}

impl ScreenModel {
    pub fn committed_entries(&self) -> &[CommittedEntry] {
        &self.committed
    }

    pub fn live_entries(&self) -> &[LiveEntry] {
        &self.live
    }

    pub fn committed_count(&self) -> usize {
        self.committed.len()
    }

    pub fn is_committed(&self, id: &str) -> bool {
        self.committed_ids.contains(id)
    }

    pub fn reset(&mut self) {
        self.committed.clear();
        self.committed_ids.clear();
        self.live.clear();
    }

    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
    }

    pub fn verbose(&self) -> bool {
        self.verbose
    }

    pub fn start_live(
        &mut self,
        id: impl Into<String>,
        kind: LiveEntryKind,
        lines: Vec<Line<'static>>,
    ) -> Result<(), ScreenModelError> {
        let id = id.into();
        if self.committed_ids.contains(&id) {
            return Err(ScreenModelError::AlreadyCommitted(id));
        }
        if self.live.iter().any(|entry| entry.id == id) {
            return Err(ScreenModelError::DuplicateLiveEntry(id));
        }
        self.live.push(LiveEntry {
            id,
            kind,
            payload: TranscriptPayload::PreRendered(non_empty_lines(lines)),
            completed: false,
            revision: 0,
            cached_render: None,
        });
        Ok(())
    }

    pub fn update_live(&mut self, id: &str, lines: Vec<Line<'static>>) -> bool {
        let Some(entry) = self.live.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        entry.payload = TranscriptPayload::PreRendered(non_empty_lines(lines));
        entry.revision = entry.revision.wrapping_add(1);
        entry.cached_render = None;
        true
    }

    pub fn apply_change<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        change: ScreenChange,
    ) -> io::Result<()> {
        match change {
            ScreenChange::Reset => self.reset(),
            ScreenChange::Remove(id) => {
                if !self.committed_ids.contains(&id) {
                    self.live.retain(|entry| entry.id != id);
                }
                self.commit_ready(terminal)?;
            }
            ScreenChange::Upsert(entry) => {
                if self.committed_ids.contains(&entry.id) {
                    return Ok(());
                }

                if let Some(current) = self.live.iter_mut().find(|current| current.id == entry.id) {
                    current.kind = entry.kind;
                    current.payload = entry.payload;
                    current.completed = entry.completed;
                    current.revision = current.revision.wrapping_add(1);
                    current.cached_render = None;
                } else {
                    self.live.push(LiveEntry {
                        id: entry.id,
                        kind: entry.kind,
                        payload: entry.payload,
                        completed: entry.completed,
                        revision: 0,
                        cached_render: None,
                    });
                }
                self.commit_ready(terminal)?;
            }
        }
        Ok(())
    }

    pub fn commit_live<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        id: &str,
    ) -> io::Result<bool> {
        let Some(entry) = self.live.first() else {
            return Ok(false);
        };
        if entry.id != id {
            return Ok(false);
        }
        self.commit_index(terminal, 0)?;
        Ok(true)
    }

    fn commit_ready<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> io::Result<()> {
        while self.live.first().is_some_and(|entry| entry.completed) {
            self.commit_index(terminal, 0)?;
        }
        Ok(())
    }

    fn commit_index<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        index: usize,
    ) -> io::Result<()> {
        let width = terminal.size()?.width as usize;
        let verbose = self.verbose;
        let lines = self.live[index]
            .rendered_at_width(width, ToolPlatform::current(), 0, verbose)
            .to_vec();
        let height = u16::try_from(lines.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a transcript entry is too tall for the terminal viewport",
            )
        })?;
        terminal.insert_before(height, |buffer| render_lines(&lines, buffer))?;
        let entry = self.live.remove(index);
        self.committed_ids.insert(entry.id.clone());
        self.committed.push(CommittedEntry {
            id: entry.id,
            kind: entry.kind,
            payload: entry.payload,
            height,
        });
        Ok(())
    }

    pub fn draw_live(&mut self, frame: &mut Frame, platform: Platform) {
        self.draw_live_at(frame, platform, 0);
    }

    pub fn draw_live_at(
        &mut self,
        frame: &mut Frame,
        platform: Platform,
        animation_elapsed_ms: u64,
    ) {
        frame.render_widget(
            Paragraph::new(self.visible_live_lines_at_width_with_clock(
                platform,
                frame.area().width as usize,
                frame.area().height as usize,
                animation_elapsed_ms,
            )),
            frame.area(),
        );
    }

    pub fn live_lines(&self, platform: Platform) -> Vec<Line<'static>> {
        self.live
            .iter()
            .filter(|entry| live_preview_enabled(entry.kind, platform))
            .flat_map(|entry| entry.lines().iter().cloned())
            .collect()
    }

    pub fn visible_live_lines(&self, platform: Platform, max_rows: usize) -> Vec<Line<'static>> {
        self.live_lines(platform)
            .into_iter()
            .take(max_rows)
            .collect()
    }

    pub fn live_lines_at_width(&mut self, platform: Platform, width: usize) -> Vec<Line<'static>> {
        self.live_lines_at_width_with_clock(platform, width, 0)
    }

    pub fn live_lines_at_width_with_clock(
        &mut self,
        platform: Platform,
        width: usize,
        animation_elapsed_ms: u64,
    ) -> Vec<Line<'static>> {
        let verbose = self.verbose;
        self.live
            .iter_mut()
            .filter(|entry| live_preview_enabled(entry.kind, platform))
            .flat_map(|entry| {
                entry
                    .rendered_at_width(
                        width,
                        ToolPlatform::current(),
                        animation_elapsed_ms,
                        verbose,
                    )
                    .to_vec()
            })
            .collect()
    }

    pub fn visible_live_lines_at_width(
        &mut self,
        platform: Platform,
        width: usize,
        max_rows: usize,
    ) -> Vec<Line<'static>> {
        self.visible_live_lines_at_width_with_clock(platform, width, max_rows, 0)
    }

    pub fn visible_live_lines_at_width_with_clock(
        &mut self,
        platform: Platform,
        width: usize,
        max_rows: usize,
        animation_elapsed_ms: u64,
    ) -> Vec<Line<'static>> {
        self.live_lines_at_width_with_clock(platform, width, animation_elapsed_ms)
            .into_iter()
            .take(max_rows)
            .collect()
    }

    pub fn first_visible_assistant_line_offset_at_width_with_clock(
        &mut self,
        platform: Platform,
        width: usize,
        animation_elapsed_ms: u64,
    ) -> Option<usize> {
        let verbose = self.verbose;
        let mut offset = 0;
        for entry in self
            .live
            .iter_mut()
            .filter(|entry| live_preview_enabled(entry.kind, platform))
        {
            if matches!(
                entry.kind,
                LiveEntryKind::Assistant | LiveEntryKind::AssistantNested
            ) {
                return Some(offset);
            }
            offset += entry
                .rendered_at_width(
                    width,
                    ToolPlatform::current(),
                    animation_elapsed_ms,
                    verbose,
                )
                .len();
        }
        None
    }
}

impl LiveEntry {
    fn rendered_at_width(
        &mut self,
        width: usize,
        platform: ToolPlatform,
        animation_elapsed_ms: u64,
        verbose: bool,
    ) -> &[Line<'static>] {
        let animation_phase = animation_elapsed_ms / 600;
        let cache_is_current = self.cached_render.as_ref().is_some_and(|cache| {
            cache.revision == self.revision
                && cache.width == width
                && cache.animation_phase == animation_phase
                && cache.verbose == verbose
        });
        if !cache_is_current {
            let lines = render_transcript_payload_with_options(
                self.kind,
                &self.payload,
                width,
                platform,
                animation_elapsed_ms,
                verbose,
            );
            self.cached_render = Some(CachedRender {
                revision: self.revision,
                width,
                animation_phase,
                verbose,
                lines,
            });
        }
        &self
            .cached_render
            .as_ref()
            .expect("live render cache is populated")
            .lines
    }
}

pub fn render_transcript_payload(
    kind: LiveEntryKind,
    payload: &TranscriptPayload,
    width: usize,
) -> Vec<Line<'static>> {
    render_transcript_payload_with_options(kind, payload, width, ToolPlatform::current(), 0, false)
}

pub fn render_transcript_payload_with_clock(
    kind: LiveEntryKind,
    payload: &TranscriptPayload,
    width: usize,
    platform: ToolPlatform,
    animation_elapsed_ms: u64,
) -> Vec<Line<'static>> {
    render_transcript_payload_with_options(
        kind,
        payload,
        width,
        platform,
        animation_elapsed_ms,
        false,
    )
}

pub fn render_transcript_payload_with_options(
    kind: LiveEntryKind,
    payload: &TranscriptPayload,
    width: usize,
    platform: ToolPlatform,
    animation_elapsed_ms: u64,
    verbose: bool,
) -> Vec<Line<'static>> {
    match payload {
        TranscriptPayload::PreRendered(lines) => render_entry_lines(kind, lines, width),
        TranscriptPayload::AssistantMarkdown(content) => {
            let content_width = width.saturating_sub(assistant_prefix_width(kind));
            let lines = assistant_markdown_lines_for_widths(
                content,
                Style::default().fg(palette::TEXT),
                content_width,
                width,
            );
            render_entry_lines(kind, &lines, width)
        }
        TranscriptPayload::Reasoning { content, expanded } => {
            render_reasoning(content, *expanded, width)
        }
        TranscriptPayload::Notice { kind, content } => render_notice(*kind, content, width),
        TranscriptPayload::Subagent(subagent) => render_subagent(subagent, width, verbose),
        TranscriptPayload::AgentLaunch(launch) => {
            render_agent_launch(launch, width, platform, animation_elapsed_ms)
        }
        TranscriptPayload::ToolHeader(header) => {
            render_tool_header(kind, header, width, platform, animation_elapsed_ms, verbose)
        }
        TranscriptPayload::ToolProgress(progress) => {
            render_tool_progress(kind, progress, width, animation_elapsed_ms)
        }
        TranscriptPayload::ToolResult(result) => render_tool_result(kind, result, width, verbose),
    }
}

fn render_tool_header(
    kind: LiveEntryKind,
    header: &ToolHeaderPayload,
    width: usize,
    platform: ToolPlatform,
    animation_elapsed_ms: u64,
    verbose: bool,
) -> Vec<Line<'static>> {
    let name = tool_header_name(&header.tool_name, header.arguments.as_ref());
    if name.is_empty() {
        return Vec::new();
    }
    let summary = tool_summary(
        &header.tool_name,
        header.arguments.as_ref(),
        &header.cwd,
        verbose,
    );
    let dot = match header.state {
        ToolCallState::Running if !tool_dot_visible(animation_elapsed_ms) => " ",
        _ => platform.dot(),
    };
    let dot_style = match header.state {
        ToolCallState::Success => Style::default().fg(palette::SUCCESS),
        ToolCallState::Error | ToolCallState::Cancelled => Style::default().fg(palette::ERROR),
        ToolCallState::Running | ToolCallState::Queued | ToolCallState::Unknown => Style::default()
            .fg(palette::INACTIVE)
            .add_modifier(ratatui::style::Modifier::DIM),
    };
    let mut lines = if name == "Bash" {
        if let Some((first_command, second_command)) = summary.split_once('\n') {
            let mut first_spans = tool_header_prefix(dot, dot_style, &name);
            first_spans.push(Span::raw("("));
            first_spans.push(Span::raw(single_line_content(first_command)));
            let first_line = truncate_line_with_ellipsis(Line::from(first_spans), width);
            let second_line = truncate_line_with_suffix(
                Line::from(vec![
                    Span::raw("  "),
                    Span::raw(single_line_content(second_command)),
                ]),
                width,
                ")",
            );
            vec![first_line, second_line]
        } else {
            vec![render_single_tool_header_line(
                dot, dot_style, &name, &summary, width,
            )]
        }
    } else {
        vec![render_single_tool_header_line(
            dot, dot_style, &name, &summary, width,
        )]
    };
    if tool_is_nested(kind, header.nested()) {
        lines
    } else {
        lines.insert(0, Line::default());
        lines
    }
}

fn tool_header_prefix(dot: &str, dot_style: Style, name: &str) -> Vec<Span<'static>> {
    vec![
        Span::styled(dot.to_string(), dot_style),
        Span::styled(" ", dot_style),
        Span::styled(
            name.to_string(),
            Style::default()
                .fg(palette::TEXT)
                .add_modifier(ratatui::style::Modifier::BOLD),
        ),
    ]
}

fn render_single_tool_header_line(
    dot: &str,
    dot_style: Style,
    name: &str,
    summary: &str,
    width: usize,
) -> Line<'static> {
    let mut spans = tool_header_prefix(dot, dot_style, name);
    let summary = single_line_content(summary);
    if !summary.is_empty() {
        spans.push(Span::raw(format!("({summary})")));
    }
    truncate_line(Line::from(spans), width)
}

fn render_tool_progress(
    kind: LiveEntryKind,
    progress: &ToolProgressPayload,
    width: usize,
    animation_elapsed_ms: u64,
) -> Vec<Line<'static>> {
    if tool_user_facing_name(&progress.tool_name) == "Bash"
        && progress.kind == ToolProgressKind::Tool
    {
        return render_shell_progress(kind, progress, width, animation_elapsed_ms);
    }
    let content = if progress.status.is_empty() {
        match progress.kind {
            ToolProgressKind::Permission => "Waiting for permission…",
            ToolProgressKind::Tool => "",
            ToolProgressKind::Classifier => "",
        }
    } else {
        progress.status.as_str()
    };
    let content = if content.is_empty() {
        progress.output.as_str()
    } else {
        content
    };
    if content.is_empty() {
        return Vec::new();
    }
    let nested = tool_is_nested(kind, progress.nested());
    let prefix = if nested { "" } else { TOOL_BODY_GUTTER };
    let content_width = width.saturating_sub(UnicodeWidthStr::width(prefix));
    let content_line = truncate_line(
        single_line_ansi_content(content, Style::default().fg(palette::INACTIVE)),
        content_width,
    );
    let gutter_style = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM);
    let mut spans = vec![Span::styled(prefix, gutter_style)];
    spans.extend(content_line.spans);
    vec![Line::from(spans)]
}

fn render_shell_progress(
    kind: LiveEntryKind,
    progress: &ToolProgressPayload,
    width: usize,
    animation_elapsed_ms: u64,
) -> Vec<Line<'static>> {
    let nested = tool_is_nested(kind, progress.agent_id.is_some());
    let content_width = shell_wrap_width(width);
    let gutter_style = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM);
    let mut content_lines = if progress.output.is_empty() {
        let timing = progress
            .started_at
            .map(|started_at| format_elapsed(animation_elapsed_ms.saturating_sub(started_at)));
        let mut timing_parts = Vec::new();
        if let Some(elapsed) = timing {
            timing_parts.push(elapsed);
        }
        if let Some(timeout) = progress.timeout.as_deref() {
            timing_parts.push(format!("timeout {timeout}"));
        };
        let label = if progress.status.is_empty() {
            "Running…"
        } else {
            progress.status.as_str()
        };
        let text = if timing_parts.is_empty() {
            label.to_string()
        } else {
            format!("{label} ({})", timing_parts.join(" · "))
        };
        vec![Line::from(Span::styled(text, gutter_style))]
    } else {
        parse_sanitized_ansi(&progress.output, Style::default().fg(palette::TEXT))
            .into_iter()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|line| truncate_line(line, content_width))
            .collect::<Vec<_>>()
    };

    if !progress.output.is_empty() {
        let total_lines = progress.output.split('\n').count();
        let extra_lines = total_lines.saturating_sub(5);
        let mut status = Vec::new();
        if !progress.status.is_empty() {
            status.push(progress.status.clone());
        }
        if extra_lines > 0 {
            status.push(format!("+{extra_lines} lines"));
        }
        if let Some(started_at) = progress.started_at {
            let elapsed = format_elapsed(animation_elapsed_ms.saturating_sub(started_at));
            if let Some(timeout) = progress.timeout.as_deref() {
                status.push(format!("({elapsed} · timeout {timeout})"));
            } else {
                status.push(format!("({elapsed})"));
            }
        } else if let Some(timeout) = progress.timeout.as_deref() {
            status.push(format!("(timeout {timeout})"));
        }
        if !status.is_empty() {
            content_lines.push(Line::from(Span::styled(status.join(" "), gutter_style)));
        }
    }

    let mut rendered = Vec::with_capacity(content_lines.len());
    for (index, line) in content_lines.into_iter().enumerate() {
        let prefix = if nested {
            ""
        } else if index == 0 {
            TOOL_BODY_GUTTER
        } else {
            TOOL_BODY_CONTINUATION_GUTTER
        };
        let mut spans = vec![Span::styled(prefix, gutter_style)];
        spans.extend(line.spans);
        rendered.push(Line::from(spans));
    }
    rendered
}

fn format_elapsed(elapsed_ms: u64) -> String {
    let total_seconds = elapsed_ms / 1_000;
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn render_tool_result(
    kind: LiveEntryKind,
    result: &ToolResultPayload,
    width: usize,
    verbose: bool,
) -> Vec<Line<'static>> {
    let is_shell = tool_user_facing_name(&result.tool_name) == "Bash";
    let shell_error =
        shell_exit_code(result.shell_completion.as_ref()).is_some_and(|exit_code| exit_code != 0);
    if result.state == ToolResultState::Success && !is_shell {
        let diff = if is_patch_tool(&result.tool_name) {
            parse_unified_diff(&result.content)
        } else {
            None
        };
        if let Some(diff) = diff {
            return render_file_edit_result(
                kind,
                &diff,
                width,
                tool_is_nested(kind, result.nested()),
            );
        }
        if is_read_tool(&result.tool_name) && !verbose {
            let is_dir = result
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("path").or(arguments.get("file_path")))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|path| result.cwd.join(path).is_dir());
            return render_tool_body(
                &[read_result_summary(&result.content, is_dir)],
                width,
                tool_is_nested(kind, result.nested()),
                Style::default().fg(palette::TEXT),
            );
        }
        if let Some(source) = file_edit_source(&result.tool_name, result.arguments.as_ref()) {
            if let Some(diff) = build_file_diff(&source.old_text, &source.new_text) {
                return render_file_edit_result(
                    kind,
                    &diff,
                    width,
                    tool_is_nested(kind, result.nested()),
                );
            }
        }
    }
    let (content_lines, style) = match result.state {
        ToolResultState::Success if is_shell => (
            shell_result_lines(
                result,
                width,
                verbose,
                tool_is_nested(kind, result.nested()),
            ),
            if shell_error {
                Style::default().fg(palette::ERROR)
            } else {
                Style::default().fg(palette::TEXT)
            },
        ),
        ToolResultState::Success => (
            success_result_lines(&result.tool_name, &result.content),
            Style::default().fg(palette::TEXT),
        ),
        ToolResultState::Error if is_shell => (
            shell_result_lines(
                result,
                width,
                verbose,
                tool_is_nested(kind, result.nested()),
            ),
            Style::default().fg(palette::ERROR),
        ),
        ToolResultState::Error => (
            error_result_lines(&result.content, verbose),
            Style::default().fg(palette::ERROR),
        ),
        ToolResultState::Cancelled => (
            Some(vec![Line::from(Span::raw(
                "Interrupted · What should Claude do instead?",
            ))]),
            Style::default()
                .fg(palette::INACTIVE)
                .add_modifier(ratatui::style::Modifier::DIM),
        ),
    };
    let Some(content_lines) = content_lines else {
        return Vec::new();
    };
    if content_lines.is_empty() {
        return Vec::new();
    }
    render_tool_body(
        &content_lines,
        width,
        tool_is_nested(kind, result.nested()),
        style,
    )
}

/// Claude's collapsed read result: `Read N lines`, or `Listed N paths` for a directory.
/// Copilot's `view` reports contents as a unified diff whose hunk body is the file.
fn read_result_summary(content: &str, is_dir: bool) -> Line<'static> {
    let count = match content.find("\n@@") {
        Some(start) => content[start + 1..]
            .trim_end()
            .lines()
            .skip(1)
            .filter(|line| !line.starts_with('\\'))
            .count(),
        None => content
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
    };
    let (verb, noun) = if is_dir {
        ("Listed", "path")
    } else {
        ("Read", "line")
    };
    Line::from(vec![
        Span::raw(format!("{verb} ")),
        Span::styled(
            count.to_string(),
            Style::default().add_modifier(ratatui::style::Modifier::BOLD),
        ),
        Span::raw(format!(" {noun}{}", if count == 1 { "" } else { "s" })),
    ])
}

fn render_file_edit_result(
    _kind: LiveEntryKind,
    diff: &FileDiff,
    width: usize,
    nested: bool,
) -> Vec<Line<'static>> {
    let mut rendered = Vec::new();

    let body_width = width.saturating_sub(if nested {
        0
    } else {
        UnicodeWidthStr::width(TOOL_BODY_GUTTER)
    });
    let summary = file_edit_summary(diff);
    let summary_lines = wrap_lines(
        &[summary],
        &WrapSpec {
            wrap_width: body_width,
            fill_width: 0,
            first_prefix: Vec::new(),
            continuation_prefix: Vec::new(),
            fill_style: None,
        },
    );
    for (index, line) in summary_lines.into_iter().enumerate() {
        rendered.push(prepend_tool_gutter(
            line,
            if nested {
                ""
            } else if index == 0 {
                TOOL_BODY_GUTTER
            } else {
                TOOL_BODY_CONTINUATION_GUTTER
            },
        ));
    }

    let hunk_width = width.saturating_sub(12).max(1);
    let max_digits = diff
        .hunks
        .iter()
        .flat_map(|hunk| hunk.rows.iter())
        .map(|row| row.number)
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        if hunk_index > 0 {
            rendered.push(prepend_tool_gutter(
                Line::from(Span::styled(
                    "...",
                    Style::default()
                        .fg(palette::INACTIVE)
                        .add_modifier(ratatui::style::Modifier::DIM),
                )),
                if nested {
                    ""
                } else {
                    TOOL_BODY_CONTINUATION_GUTTER
                },
            ));
        }
        for row in &hunk.rows {
            for line in render_diff_row(row, hunk_width, max_digits) {
                rendered.push(prepend_tool_gutter(
                    line,
                    if nested {
                        ""
                    } else {
                        TOOL_BODY_CONTINUATION_GUTTER
                    },
                ));
            }
        }
    }
    rendered
}

/// The proposed edit shown inside an approval prompt, like Claude's `Edit file` preview:
/// numbered diff rows between dashed `╌` rules, capped at `max_rows` diff rows.
pub fn render_approval_diff(diff_text: &str, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let Some(diff) = parse_unified_diff(diff_text) else {
        return Vec::new();
    };
    let mut rows = render_file_edit_result(LiveEntryKind::Tool, &diff, width, true);
    rows.remove(0); // the `Added N lines` summary
    if rows.is_empty() {
        return Vec::new();
    }
    let hidden = rows.len().saturating_sub(max_rows);
    if hidden > 0 {
        rows.truncate(max_rows);
        rows.push(Line::from(Span::styled(
            format!("… +{hidden} {}", line_word(hidden)),
            Style::default().fg(palette::INACTIVE),
        )));
    }
    let rule = Line::from(Span::styled(
        "╌".repeat(width),
        Style::default().fg(palette::SUBTLE),
    ));
    let mut lines = vec![rule.clone()];
    lines.extend(rows);
    lines.push(rule);
    lines
}

fn file_edit_summary(diff: &FileDiff) -> Line<'static> {
    let mut spans = Vec::new();
    if diff.additions == 0 && diff.removals > 0 {
        spans.push(Span::raw("Removed "));
        append_bold_count(&mut spans, diff.removals);
        spans.push(Span::raw(format!(" {}", line_word(diff.removals))));
    } else {
        spans.push(Span::raw("Added "));
        append_bold_count(&mut spans, diff.additions);
        spans.push(Span::raw(format!(" {}", line_word(diff.additions))));
        if diff.removals > 0 {
            spans.push(Span::raw(", removed "));
            append_bold_count(&mut spans, diff.removals);
            spans.push(Span::raw(format!(" {}", line_word(diff.removals))));
        }
    }
    Line::from(spans)
}

fn append_bold_count(spans: &mut Vec<Span<'static>>, count: usize) {
    spans.push(Span::styled(
        count.to_string(),
        Style::default().add_modifier(ratatui::style::Modifier::BOLD),
    ));
}

fn line_word(count: usize) -> &'static str {
    if count == 1 {
        "line"
    } else {
        "lines"
    }
}

fn render_diff_row(row: &DiffRow, hunk_width: usize, max_digits: usize) -> Vec<Line<'static>> {
    let (sigil, gutter_style, content_style, word_style, fill_style) = match row.kind {
        DiffRowKind::Context => (
            ' ',
            Style::default()
                .fg(palette::INACTIVE)
                .add_modifier(ratatui::style::Modifier::DIM),
            Style::default().fg(palette::TEXT),
            Style::default().fg(palette::TEXT),
            None,
        ),
        DiffRowKind::Removed => (
            '-',
            Style::default().fg(palette::TEXT).bg(palette::DIFF_REMOVED),
            Style::default().fg(palette::TEXT).bg(palette::DIFF_REMOVED),
            Style::default()
                .fg(palette::TEXT)
                .bg(palette::DIFF_REMOVED_WORD),
            Some(Style::default().fg(palette::TEXT).bg(palette::DIFF_REMOVED)),
        ),
        DiffRowKind::Added => (
            '+',
            Style::default().fg(palette::TEXT).bg(palette::DIFF_ADDED),
            Style::default().fg(palette::TEXT).bg(palette::DIFF_ADDED),
            Style::default()
                .fg(palette::TEXT)
                .bg(palette::DIFF_ADDED_WORD),
            Some(Style::default().fg(palette::TEXT).bg(palette::DIFF_ADDED)),
        ),
    };
    let gutter = format!(" {:>width$} {sigil}", row.number, width = max_digits);
    let continuation = format!("{}{}", " ".repeat(max_digits + 2), sigil);
    let content = Line::from(
        row.segments
            .iter()
            .map(|segment| {
                Span::styled(
                    segment.text.clone(),
                    if segment.changed {
                        word_style
                    } else {
                        content_style
                    },
                )
            })
            .collect::<Vec<_>>(),
    );
    wrap_lines(
        &[content],
        &WrapSpec {
            wrap_width: hunk_width,
            fill_width: if row.kind == DiffRowKind::Context {
                0
            } else {
                hunk_width
            },
            first_prefix: vec![Span::styled(gutter, gutter_style)],
            continuation_prefix: vec![Span::styled(continuation, gutter_style)],
            fill_style,
        },
    )
}

fn prepend_tool_gutter(line: Line<'static>, prefix: &str) -> Line<'static> {
    if prefix.is_empty() {
        return line;
    }
    let gutter_style = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM);
    let mut spans = vec![Span::styled(prefix.to_string(), gutter_style)];
    spans.extend(line.spans);
    Line::from(spans)
}

fn shell_result_lines(
    result: &ToolResultPayload,
    width: usize,
    verbose: bool,
    nested: bool,
) -> Option<Vec<Line<'static>>> {
    let completion = result.shell_completion.as_ref();
    let exit_code = shell_exit_code(completion);
    let output = shell_output(result, completion);
    let output_is_empty = output.trim().is_empty();
    let output_truncated = completion
        .and_then(|completion| completion.exit.as_ref())
        .and_then(|exit| exit.output_truncated)
        .unwrap_or(false);

    if exit_code == Some(1) && output_is_empty {
        if let Some(message) = shell_empty_exit_message(result, completion) {
            return Some(vec![Line::from(message)]);
        }
    }

    let mut lines = if exit_code.is_some_and(|exit_code| exit_code != 0) {
        let mut error_content =
            format!("Error: Exit code {}", exit_code.expect("exit code exists"));
        if !output_is_empty {
            error_content.push('\n');
            error_content.push_str(&output);
        }
        error_result_lines(&error_content, verbose)?
    } else if result.state == ToolResultState::Error {
        error_result_lines(&result.content, verbose)?
    } else if output_is_empty {
        let text =
            if completion.is_some_and(|completion| completion.image_detected) || output_truncated {
                None
            } else if is_silent_shell_command(result.arguments.as_ref()) {
                Some("Done")
            } else {
                Some("(No output)")
            };
        text.map(|text| vec![Line::from(text)]).unwrap_or_default()
    } else {
        shell_output_lines(&output, width, verbose, nested)
    };

    if output_truncated {
        lines.push(shell_output_truncated_marker());
    }
    if completion.is_some_and(|completion| completion.image_detected) {
        lines.push(shell_image_marker());
    }
    (!lines.is_empty()).then_some(lines)
}

fn shell_output(result: &ToolResultPayload, completion: Option<&ShellCompletion>) -> String {
    if let Some(completion) = completion {
        completion
            .output
            .clone()
            .filter(|output| !output.trim().is_empty())
            .or_else(|| {
                completion
                    .exit
                    .as_ref()
                    .and_then(|exit| exit.output_preview.clone())
                    .filter(|output| !output.trim().is_empty())
            })
            .or_else(|| (!result.content.trim().is_empty()).then(|| result.content.clone()))
            .or_else(|| result.partial_output.clone())
            .unwrap_or_default()
    } else {
        if result.content.trim().is_empty() {
            String::new()
        } else {
            result.content.clone()
        }
    }
}

fn shell_exit_code(completion: Option<&ShellCompletion>) -> Option<i64> {
    completion.and_then(|completion| completion.exit.as_ref().map(|exit| exit.exit_code))
}

fn shell_empty_exit_message(
    result: &ToolResultPayload,
    completion: Option<&ShellCompletion>,
) -> Option<&'static str> {
    if shell_exit_code(completion) != Some(1) {
        return None;
    }
    let command = shell_command(result.arguments.as_ref())?
        .split_whitespace()
        .next()?;
    match command
        .trim_matches(['\'', '"'])
        .rsplit(['/', '\\'])
        .next()?
        .to_ascii_lowercase()
        .as_str()
    {
        "grep" | "rg" => Some("No matches found"),
        "find" => Some("Some directories were inaccessible"),
        "diff" => Some("Files differ"),
        "test" | "[" => Some("Condition is false"),
        _ => None,
    }
}

fn shell_command(arguments: Option<&serde_json::Value>) -> Option<&str> {
    let arguments = arguments?;
    arguments.as_str().or_else(|| {
        ["command", "cmd", "script", "fullCommandText"]
            .iter()
            .find_map(|key| arguments.get(*key).and_then(serde_json::Value::as_str))
    })
}

fn shell_output_lines(
    output: &str,
    width: usize,
    verbose: bool,
    nested: bool,
) -> Vec<Line<'static>> {
    let wrap_width = shell_wrap_width(width);
    let (mut lines, estimated_total) = wrapped_shell_output(output, wrap_width, verbose);
    if !verbose && (lines.len() > 4 || estimated_total > 4) {
        lines.truncate(3);
        lines.push(shell_truncation_marker(
            estimated_total.saturating_sub(3),
            nested,
        ));
    }
    lines
}

fn wrapped_shell_output(
    output: &str,
    wrap_width: usize,
    verbose: bool,
) -> (Vec<Line<'static>>, usize) {
    let character_count = output.chars().count();
    let guard = wrap_width.saturating_mul(3).saturating_mul(4);
    let bounded = !verbose && character_count > guard;
    let source = if bounded {
        output.chars().take(guard).collect::<String>()
    } else {
        output.to_string()
    };
    let source = format_shell_json(&source);
    let parsed = trimmed_styled_lines(parse_sanitized_ansi(&source, Style::default()));
    let lines = wrap_lines(
        &parsed,
        &WrapSpec {
            wrap_width,
            fill_width: 0,
            first_prefix: Vec::new(),
            continuation_prefix: Vec::new(),
            fill_style: None,
        },
    )
    .into_iter()
    .map(trim_trailing_whitespace)
    .collect::<Vec<_>>();
    if !bounded {
        return (lines.clone(), lines.len());
    }

    let physical_lines = output.split('\n').count();
    let estimated_by_width = character_count.div_ceil(wrap_width);
    (lines, physical_lines.max(estimated_by_width))
}

fn format_shell_json(output: &str) -> String {
    if output.chars().count() > 10_000 || output.contains('\u{1b}') {
        return output.to_string();
    }

    output
        .split('\n')
        .map(|line| {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                return line.to_string();
            };
            let Ok(pretty) = serde_json::to_string_pretty(&value) else {
                return line.to_string();
            };
            if serde_json::from_str::<serde_json::Value>(&pretty).ok() == Some(value) {
                pretty
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn shell_wrap_width(width: usize) -> usize {
    width.saturating_sub(10).max(10)
}

fn trim_trailing_whitespace(line: Line<'static>) -> Line<'static> {
    let mut chars = line
        .spans
        .into_iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .chars()
                .collect::<Vec<_>>()
                .into_iter()
                .map(move |character| (character, style))
        })
        .collect::<Vec<_>>();
    while chars
        .last()
        .is_some_and(|(character, _)| character.is_whitespace())
    {
        chars.pop();
    }
    styled_chars_to_line(chars)
}

fn shell_truncation_marker(remaining: usize, nested: bool) -> Line<'static> {
    let dim = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM);
    let mut spans = vec![Span::styled(format!("… +{remaining} lines"), dim)];
    if !nested {
        spans.push(Span::styled(" (", dim));
        spans.push(Span::styled(
            "ctrl+o",
            dim.add_modifier(ratatui::style::Modifier::BOLD),
        ));
        spans.push(Span::styled(" to expand)", dim));
    }
    Line::from(spans)
}

fn shell_output_truncated_marker() -> Line<'static> {
    Line::from(Span::styled(
        "… output truncated (full output unavailable)",
        Style::default()
            .fg(palette::INACTIVE)
            .add_modifier(ratatui::style::Modifier::DIM),
    ))
}

fn shell_image_marker() -> Line<'static> {
    Line::from(Span::styled(
        "[Image data detected and sent to Claude]",
        Style::default()
            .fg(palette::INACTIVE)
            .add_modifier(ratatui::style::Modifier::DIM),
    ))
}

fn tool_is_nested(kind: LiveEntryKind, payload_is_nested: bool) -> bool {
    matches!(kind, LiveEntryKind::ToolNested) || payload_is_nested
}

fn success_result_lines(tool_name: &str, content: &str) -> Option<Vec<Line<'static>>> {
    let mut lines = trimmed_styled_lines(parse_sanitized_ansi(content, Style::default()));
    if lines.is_empty() {
        return None;
    }
    if tool_user_facing_name(tool_name) == "Write" && lines.len() > 10 {
        let remaining = lines.len() - 10;
        lines.truncate(10);
        lines.push(Line::from(vec![
            Span::styled("… +", Style::default().fg(palette::INACTIVE)),
            Span::styled(
                remaining.to_string(),
                Style::default().fg(palette::INACTIVE),
            ),
            Span::styled(
                if remaining == 1 {
                    " line ("
                } else {
                    " lines ("
                },
                Style::default().fg(palette::INACTIVE),
            ),
            Span::styled(
                "ctrl+o",
                Style::default()
                    .fg(palette::INACTIVE)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            ),
            Span::styled(" to expand)", Style::default().fg(palette::INACTIVE)),
        ]));
    }
    Some(lines)
}

fn error_result_lines(content: &str, verbose: bool) -> Option<Vec<Line<'static>>> {
    let mut lines = parse_sanitized_ansi(content, Style::default())
        .into_iter()
        .map(|line| {
            line.spans
                .into_iter()
                .flat_map(|span| {
                    let style = span.style;
                    span.content
                        .chars()
                        .map(move |character| (character, style))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    strip_error_wrappers_from_styled(&mut lines);
    trim_styled_lines(&mut lines);
    let visible = styled_lines_to_string(&lines);
    if visible.is_empty() {
        return None;
    }
    if !verbose && visible.contains("InputValidationError") {
        return Some(vec![Line::from("Invalid tool parameters")]);
    }
    if !visible.starts_with("Error: ") && !visible.starts_with("Cancelled: ") {
        let first_line = lines.first_mut().expect("visible text has a first line");
        let mut prefix = "Error: "
            .chars()
            .map(|character| (character, Style::default()))
            .collect::<Vec<_>>();
        prefix.append(first_line);
        *first_line = prefix;
    }

    let mut lines = lines
        .into_iter()
        .map(styled_chars_to_line)
        .collect::<Vec<_>>();
    if !verbose && lines.len() > 10 {
        let remaining = lines.len() - 10;
        lines.truncate(10);
        lines.push(Line::from(vec![
            Span::styled("… +", Style::default().fg(palette::INACTIVE)),
            Span::styled(
                remaining.to_string(),
                Style::default().fg(palette::INACTIVE),
            ),
            Span::styled(
                if remaining == 1 {
                    " line ("
                } else {
                    " lines ("
                },
                Style::default().fg(palette::INACTIVE),
            ),
            Span::styled(
                "ctrl+o",
                Style::default()
                    .fg(palette::INACTIVE)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            ),
            Span::styled(" to see all)", Style::default().fg(palette::INACTIVE)),
        ]));
    }
    Some(lines)
}

fn strip_error_wrappers_from_styled(lines: &mut [Vec<(char, Style)>]) {
    for line in lines {
        for tag in [
            "<tool_use_error>",
            "</tool_use_error>",
            "<error>",
            "</error>",
            "<sandbox_violation>",
            "</sandbox_violation>",
        ] {
            loop {
                let text = line
                    .iter()
                    .map(|(character, _)| *character)
                    .collect::<String>();
                let Some(start_byte) = text.find(tag) else {
                    break;
                };
                let start = text[..start_byte].chars().count();
                let end = start + tag.chars().count();
                line.drain(start..end);
            }
        }
    }
}

fn trim_styled_lines(lines: &mut Vec<Vec<(char, Style)>>) {
    while let Some(line) = lines.first_mut() {
        while line
            .first()
            .is_some_and(|(character, _)| character.is_whitespace())
        {
            line.remove(0);
        }
        if line.is_empty() {
            lines.remove(0);
        } else {
            break;
        }
    }
    while let Some(line) = lines.last_mut() {
        while line
            .last()
            .is_some_and(|(character, _)| character.is_whitespace())
        {
            line.pop();
        }
        if line.is_empty() {
            lines.pop();
        } else {
            break;
        }
    }
}

fn styled_lines_to_string(lines: &[Vec<(char, Style)>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.iter()
                .map(|(character, _)| *character)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn styled_chars_to_line(chars: Vec<(char, Style)>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (character, style) in chars {
        if let Some(span) = spans.last_mut().filter(|span| span.style == style) {
            span.content.to_mut().push(character);
        } else {
            spans.push(Span::styled(character.to_string(), style));
        }
    }
    Line::from(spans)
}

fn trimmed_styled_lines(mut lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    while lines
        .first()
        .is_some_and(|line| line.to_string().trim().is_empty())
    {
        lines.remove(0);
    }
    while lines
        .last()
        .is_some_and(|line| line.to_string().trim().is_empty())
    {
        lines.pop();
    }
    lines
}

fn single_line_content(content: &str) -> String {
    let mut single_line = String::with_capacity(content.len());
    let mut characters = content.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                if characters.peek() == Some(&'\n') {
                    characters.next();
                }
                single_line.push(' ');
            }
            '\n' => single_line.push(' '),
            character => single_line.push(character),
        }
    }
    single_line
}

fn single_line_ansi_content(content: &str, base_style: Style) -> Line<'static> {
    parse_sanitized_ansi(&single_line_content(content), base_style)
        .into_iter()
        .next()
        .unwrap_or_default()
}

const TOOL_BODY_GUTTER: &str = "  ⎿ \u{00a0}";
const TOOL_BODY_CONTINUATION_GUTTER: &str = "     ";

fn render_tool_body(
    lines: &[Line<'static>],
    width: usize,
    nested: bool,
    body_style: Style,
) -> Vec<Line<'static>> {
    let content_width = width.saturating_sub(if nested {
        0
    } else {
        UnicodeWidthStr::width(TOOL_BODY_GUTTER)
    });
    let wrapped = wrap_lines(
        lines,
        &WrapSpec {
            wrap_width: content_width,
            fill_width: 0,
            first_prefix: Vec::new(),
            continuation_prefix: Vec::new(),
            fill_style: None,
        },
    );
    let mut rendered = Vec::with_capacity(wrapped.len());
    for (index, line) in wrapped.into_iter().enumerate() {
        let prefix = if nested {
            ""
        } else if index == 0 {
            TOOL_BODY_GUTTER
        } else {
            TOOL_BODY_CONTINUATION_GUTTER
        };
        let gutter_style = Style::default()
            .fg(palette::INACTIVE)
            .add_modifier(ratatui::style::Modifier::DIM);
        let mut spans = vec![Span::styled(prefix, gutter_style)];
        spans.extend(
            line.spans
                .into_iter()
                .map(|span| Span::styled(span.content, body_style.patch(span.style))),
        );
        rendered.push(Line::from(spans));
    }
    rendered
}

fn truncate_line_with_ellipsis(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    if width == 0 {
        return Line::default();
    }
    let mut truncated = truncate_line(line, width.saturating_sub(1));
    truncated.spans.push(Span::raw("…"));
    truncated
}

fn truncate_line_with_suffix(line: Line<'static>, width: usize, suffix: &str) -> Line<'static> {
    let suffix_width = UnicodeWidthStr::width(suffix);
    if line.width().saturating_add(suffix_width) <= width {
        let mut spans = line.spans;
        spans.push(Span::raw(suffix.to_string()));
        return Line::from(spans);
    }
    let mut truncated = truncate_line_with_ellipsis(line, width.saturating_sub(suffix_width));
    truncated.spans.push(Span::raw(suffix.to_string()));
    truncated
}

fn truncate_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut remaining = width;
    let mut spans = Vec::new();
    for span in line.spans {
        let mut content = String::new();
        for grapheme in
            unicode_segmentation::UnicodeSegmentation::graphemes(span.content.as_ref(), true)
        {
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

fn tool_dot_visible(animation_elapsed_ms: u64) -> bool {
    (animation_elapsed_ms / 600).is_multiple_of(2)
}

fn assistant_prefix_width(kind: LiveEntryKind) -> usize {
    match kind {
        LiveEntryKind::Assistant => UnicodeWidthStr::width(assistant_dot_with_space()),
        LiveEntryKind::AssistantNested => 0,
        LiveEntryKind::User
        | LiveEntryKind::Bash
        | LiveEntryKind::Tool
        | LiveEntryKind::ToolNested
        | LiveEntryKind::Other => 0,
    }
}

fn render_reasoning(content: &str, expanded: bool, width: usize) -> Vec<Line<'static>> {
    let body_style = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM | ratatui::style::Modifier::ITALIC);
    let lines = if expanded {
        assistant_markdown_lines_for_widths(content, body_style, width.saturating_sub(2), width)
    } else {
        vec![Line::from(Span::styled("Thinking…", body_style))]
    };
    render_prefixed_lines(&lines, width, "✻ ", Style::default().fg(palette::SUBTLE))
}

fn render_notice(kind: NoticeKind, content: &str, width: usize) -> Vec<Line<'static>> {
    let (style, prefix_style) = match kind {
        NoticeKind::Diagnostic => (
            Style::default().fg(palette::SUBTLE),
            Style::default().fg(palette::SUBTLE),
        ),
        NoticeKind::Warning => (
            Style::default().fg(palette::TEXT),
            Style::default().fg(palette::WARNING),
        ),
        NoticeKind::Error => (
            Style::default().fg(palette::TEXT),
            Style::default().fg(palette::ERROR),
        ),
        NoticeKind::Approval => (
            Style::default().fg(palette::TEXT),
            Style::default().fg(palette::PERMISSION),
        ),
    };
    let lines = vec![Line::from(Span::styled(content.to_string(), style))];
    render_prefixed_lines(&lines, width, assistant_dot_with_space(), prefix_style)
}

fn render_prefixed_lines(
    lines: &[Line<'static>],
    width: usize,
    prefix: &str,
    prefix_style: Style,
) -> Vec<Line<'static>> {
    let mut rendered = vec![Line::default()];
    rendered.extend(wrap_lines(
        lines,
        &WrapSpec {
            wrap_width: width,
            fill_width: 0,
            first_prefix: vec![Span::styled(prefix.to_string(), prefix_style)],
            continuation_prefix: vec![Span::raw("  ")],
            fill_style: None,
        },
    ));
    rendered
}

fn render_subagent(subagent: &SubagentPayload, width: usize, _verbose: bool) -> Vec<Line<'static>> {
    let nested = subagent.agent_id.is_some();
    let mut rendered = render_subagent_header(subagent, width, nested);
    let Some(summary) = subagent_summary(subagent) else {
        return rendered;
    };
    let body_width = width.saturating_sub(if nested {
        0
    } else {
        UnicodeWidthStr::width(TOOL_BODY_GUTTER)
    });
    let summary_lines = wrap_lines(
        &[summary],
        &WrapSpec {
            wrap_width: body_width,
            fill_width: 0,
            first_prefix: Vec::new(),
            continuation_prefix: Vec::new(),
            fill_style: None,
        },
    );
    let gutter_style = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM);
    for (index, line) in summary_lines.into_iter().enumerate() {
        let prefix = if nested {
            ""
        } else if index == 0 {
            TOOL_BODY_GUTTER
        } else {
            TOOL_BODY_CONTINUATION_GUTTER
        };
        let mut spans = vec![Span::styled(prefix, gutter_style)];
        spans.extend(line.spans);
        rendered.push(Line::from(spans));
    }
    rendered
}

fn render_agent_launch(
    launch: &AgentLaunchPayload,
    width: usize,
    platform: ToolPlatform,
    animation_elapsed_ms: u64,
) -> Vec<Line<'static>> {
    // Each launched agent renders like Claude's `Agent(description)` call with a `Done (…)` row.
    let _ = (platform, animation_elapsed_ms);
    let dim = Style::default()
        .fg(palette::INACTIVE)
        .add_modifier(ratatui::style::Modifier::DIM);
    let mut lines = Vec::new();
    for agent in &launch.agents {
        let description = if agent.description.is_empty() {
            single_line_content(&agent.prompt)
        } else {
            agent.description.clone()
        };
        let subagent = SubagentPayload {
            tool_call_id: String::new(),
            description,
            state: agent.state,
            error: agent.error.clone(),
            duration_ms: agent.duration_ms,
            total_tool_calls: agent.total_tool_calls,
            total_tokens: agent.total_tokens,
            agent_id: None,
        };
        lines.extend(render_subagent(&subagent, width, false));
        if matches!(agent.state, ToolCallState::Running | ToolCallState::Queued) {
            lines.push(Line::from(vec![
                Span::styled(TOOL_BODY_GUTTER, dim),
                Span::styled("Running…", dim),
            ]));
        }
        if !launch.expanded {
            continue;
        }
        let response = agent.response.as_deref().unwrap_or_default().trim();
        for line in response.lines() {
            lines.extend(wrap_lines(
                &[Line::from(Span::styled(line.trim_end().to_string(), dim))],
                &WrapSpec {
                    wrap_width: width
                        .saturating_sub(UnicodeWidthStr::width(TOOL_BODY_CONTINUATION_GUTTER)),
                    fill_width: 0,
                    first_prefix: vec![Span::raw(TOOL_BODY_CONTINUATION_GUTTER)],
                    continuation_prefix: vec![Span::raw(TOOL_BODY_CONTINUATION_GUTTER)],
                    fill_style: None,
                },
            ));
        }
    }
    lines
}

fn render_subagent_header(
    subagent: &SubagentPayload,
    width: usize,
    nested: bool,
) -> Vec<Line<'static>> {
    let dot_style = match subagent.state {
        ToolCallState::Success => Style::default().fg(palette::SUCCESS),
        ToolCallState::Error | ToolCallState::Cancelled => Style::default().fg(palette::ERROR),
        ToolCallState::Running | ToolCallState::Queued | ToolCallState::Unknown => Style::default()
            .fg(palette::INACTIVE)
            .add_modifier(ratatui::style::Modifier::DIM),
    };
    let dot = ToolPlatform::current().dot();
    let mut spans = tool_header_prefix(dot, dot_style, "Agent");
    if !subagent.description.is_empty() {
        spans.push(Span::raw(format!("({})", subagent.description)));
    }
    let mut lines = vec![truncate_line(Line::from(spans), width)];
    if !nested {
        lines.insert(0, Line::default());
    }
    lines
}

fn subagent_summary(subagent: &SubagentPayload) -> Option<Line<'static>> {
    let label = match subagent.state {
        ToolCallState::Success => "Done".to_string(),
        ToolCallState::Cancelled => "Cancelled".to_string(),
        ToolCallState::Error => subagent
            .error
            .as_deref()
            .map_or_else(|| "Failed".to_string(), |error| format!("Failed: {error}")),
        ToolCallState::Queued | ToolCallState::Running | ToolCallState::Unknown => return None,
    };
    let mut details = Vec::new();
    if let Some(tool_calls) = subagent.total_tool_calls {
        if tool_calls >= 0 {
            details.push(format!(
                "{tool_calls} tool {}",
                if tool_calls == 1 { "use" } else { "uses" }
            ));
        }
    }
    if let Some(tokens) = subagent.total_tokens {
        if tokens >= 0 {
            details.push(if tokens < 1_000 {
                format!("{tokens} tokens")
            } else {
                format!("{:.1}k tokens", tokens as f64 / 1_000.0)
            });
        }
    }
    if let Some(duration_ms) = subagent.duration_ms {
        if duration_ms >= 0 {
            details.push(format_elapsed(duration_ms as u64));
        }
    }
    let summary = if details.is_empty() {
        label
    } else {
        format!("{label} ({})", details.join(" · "))
    };
    Some(Line::from(summary))
}

pub fn render_entry_lines(
    kind: LiveEntryKind,
    lines: &[Line<'static>],
    width: usize,
) -> Vec<Line<'static>> {
    let lines = match kind {
        LiveEntryKind::User => wrap_lines(lines, &user_wrap_spec(width)),
        LiveEntryKind::Assistant => wrap_lines(lines, &assistant_wrap_spec(width)),
        LiveEntryKind::AssistantNested => wrap_lines(lines, &assistant_nested_wrap_spec(width)),
        LiveEntryKind::Bash
        | LiveEntryKind::Tool
        | LiveEntryKind::ToolNested
        | LiveEntryKind::Other => lines.to_vec(),
    };
    let has_top_level_spacing = !matches!(kind, LiveEntryKind::AssistantNested);
    let mut rendered = Vec::with_capacity(lines.len() + usize::from(has_top_level_spacing));
    if has_top_level_spacing {
        rendered.push(Line::default());
    }
    rendered.extend(lines);
    rendered
}

fn user_wrap_spec(columns: usize) -> WrapSpec {
    WrapSpec {
        wrap_width: columns.saturating_sub(1),
        fill_width: columns,
        first_prefix: vec![Span::styled("❯ ", Style::default().fg(palette::SUBTLE))],
        continuation_prefix: Vec::new(),
        fill_style: Some(Style::default().bg(palette::USER_MESSAGE_BACKGROUND)),
    }
}

fn assistant_wrap_spec(columns: usize) -> WrapSpec {
    WrapSpec {
        wrap_width: columns,
        fill_width: columns,
        first_prefix: vec![Span::styled(
            assistant_dot_with_space(),
            Style::default().fg(palette::TEXT),
        )],
        continuation_prefix: vec![Span::raw("  ")],
        fill_style: None,
    }
}

fn assistant_nested_wrap_spec(columns: usize) -> WrapSpec {
    WrapSpec {
        wrap_width: columns,
        fill_width: columns,
        first_prefix: Vec::new(),
        continuation_prefix: Vec::new(),
        fill_style: None,
    }
}

fn assistant_dot_with_space() -> &'static str {
    match ToolPlatform::current() {
        ToolPlatform::MacOs => "⏺ ",
        ToolPlatform::WindowsLinux => "● ",
    }
}

fn non_empty_lines(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    if lines.is_empty() {
        vec![Line::default()]
    } else {
        lines
    }
}

fn render_lines(lines: &[Line<'static>], buffer: &mut Buffer) {
    Paragraph::new(lines.to_vec()).render(buffer.area, buffer);
}
