use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use picopilot::ansi::sanitize_ansi;
use picopilot::events::{EventUpdate, ShellCompletion, ShellExitMetadata};
use picopilot::palette;
use picopilot::screen_model::{
    enter_main_screen, live_preview_enabled, render_entry_lines, render_transcript_payload,
    render_transcript_payload_with_clock, render_transcript_payload_with_options, terminal_options,
    LiveEntryKind, Platform, ScreenChange, ScreenEntry, ScreenModel, ToolCallState,
    ToolHeaderPayload, ToolPlatform, ToolProgressKind, ToolProgressPayload, ToolResultPayload,
    ToolResultState, TranscriptPayload, FIXED_LIVE_REGION_HEIGHT,
};
use picopilot::tui::{cleanup_after_quit, App, ChatEntry};
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::{Terminal, Viewport};
use serde_json::json;
use unicode_width::UnicodeWidthStr;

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

fn terminal_text(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

fn buffer_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

fn row_containing(terminal: &Terminal<TestBackend>, text: &str) -> u16 {
    buffer_rows(terminal)
        .iter()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("expected buffer row containing {text:?}")) as u16
}

fn cell_at_text(terminal: &Terminal<TestBackend>, text: &str) -> ratatui::buffer::Cell {
    let buffer = terminal.backend().buffer();
    for y in 0..buffer.area.height {
        for start in 0..buffer.area.width {
            let mut rendered = String::new();
            for x in start..buffer.area.width {
                rendered.push_str(buffer[(x, y)].symbol());
                if rendered == text {
                    return buffer[(start, y)].clone();
                }
                if !text.starts_with(&rendered) {
                    break;
                }
            }
        }
    }
    panic!("expected buffer cell for {text:?}");
}

fn buffer_row_display_width(terminal: &Terminal<TestBackend>, row: u16) -> usize {
    let buffer = terminal.backend().buffer();
    let mut width = 0;
    let mut column = 0;
    while column < buffer.area.width {
        let cell_width = UnicodeWidthStr::width(buffer[(column, row)].symbol()).max(1);
        width += cell_width;
        column = column.saturating_add(cell_width as u16);
    }
    width
}

fn type_input(app: &mut App, input: &str) {
    for character in input.chars() {
        picopilot::tui::handle_key(
            app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
        );
    }
}

#[test]
fn context_command_replaces_usage_and_ctrl_u_opens_the_same_view() {
    let mut app = App::new(None);
    type_input(&mut app, "/context");
    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::LoadUsageCommand
    );
    assert_eq!(
        picopilot::tui::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)
        ),
        picopilot::tui::UiAction::LoadUsage
    );
    type_input(&mut app, "/usage");
    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::LocalCommandError("Unknown command: /usage".into())
    );
    type_input(&mut app, "/");
    let terminal = draw_startup(&app, 80, 22);
    assert!(terminal_text(&terminal).contains("/context"));
    assert!(!terminal_text(&terminal).contains("/usage"));
}

fn measured_context_app() -> App {
    use picopilot::events::{
        ContextAttributionSnapshot, ContextCategorySnapshot, UsageMetricsSnapshot, UsageSnapshot,
    };
    let mut app = App::new(Some("test-model".into()));
    app.apply(EventUpdate::Usage(UsageSnapshot {
        current_tokens: 40000,
        token_limit: 200000,
        messages: 4,
        conversation_tokens: None,
        system_tokens: None,
        tool_definitions_tokens: None,
    }));
    app.set_usage(
        UsageMetricsSnapshot {
            total_nano_aiu: Some(2000000000.0),
            total_premium_request_cost: 3.0,
            total_user_requests: 4,
            total_api_duration_ms: 500,
            current_model: Some("test-model".into()),
        },
        Some(ContextAttributionSnapshot {
            model_id: "test-model".into(),
            total_tokens: 40000,
            prompt_token_limit: 200000,
            categories: [
                ("System instructions", 10000),
                ("Custom instructions", 10000),
                ("Tool definitions", 10000),
                ("MCP tool definitions", 0),
                ("Messages and tool results", 10000),
            ]
            .into_iter()
            .map(|(label, tokens)| ContextCategorySnapshot {
                label: label.into(),
                tokens,
            })
            .collect(),
            compactions: 2,
        }),
    );
    app
}

#[test]
fn context_all_shows_live_usage_without_inventing_missing_categories() {
    let mut app = measured_context_app();
    app.set_context_attribution(None);
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    type_input(&mut app, "/context all");
    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::LoadUsageCommand
    );
    let terminal = draw_startup(&app, 120, 50);
    let text = terminal_text(&terminal);
    assert!(text.contains("40,000/200,000 tokens (20.0%)"));
    assert!(text.contains("Breakdown unavailable"));
    assert!(text.contains("Live source: 40,000/200,000"));
    assert!(text.contains("Per-item costs unavailable"));
    assert!(!text.contains("MCP tool definitions: 0"));
}

fn context_live(app: &mut App, used: i64, limit: i64) {
    app.apply(EventUpdate::Usage(picopilot::events::UsageSnapshot {
        current_tokens: used,
        token_limit: limit,
        messages: 0,
        conversation_tokens: None,
        system_tokens: None,
        tool_definitions_tokens: None,
    }));
}

fn context_snapshot(app: &mut App, total: i64, limit: i64, amounts: &[i64]) {
    app.set_context_attribution(Some(picopilot::events::ContextAttributionSnapshot {
        model_id: "test-model".into(),
        total_tokens: total,
        prompt_token_limit: limit,
        compactions: 2,
        categories: palette::CONTEXT_CATEGORIES
            .iter()
            .zip(amounts)
            .map(
                |((label, _), tokens)| picopilot::events::ContextCategorySnapshot {
                    label: (*label).into(),
                    tokens: *tokens,
                },
            )
            .collect(),
    }));
}

fn open_context(app: &mut App, expanded: bool) {
    picopilot::tui::handle_key(app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    type_input(app, if expanded { "/context all" } else { "/context" });
    assert_eq!(
        picopilot::tui::handle_key(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::LoadUsageCommand
    );
}

#[test]
fn context_reconciles_sources_without_changing_measured_amounts() {
    let mut app = measured_context_app();
    context_live(&mut app, 50_000, 200_000);
    open_context(&mut app, true);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Unattributed usage: 10,000"), "{text}");
    assert!(text.contains("Attribution source: 40,000/200,000"));
    assert!(text.contains("Source totals differ"));
    assert!(text.contains("System instructions: 10,000"));
    context_live(&mut app, 20_000, 200_000);
    let terminal = draw_startup(&app, 120, 60);
    let text = terminal_text(&terminal);
    assert!(text.contains("Category snapshot exceeds live usage; pending refresh"));
    assert!(text.contains("System instructions: 10,000"));
    let colored_used = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .filter(|cell| {
            matches!(cell.symbol(), "⛁" | "⛀") && cell.fg == palette::CONTEXT_CATEGORIES[1].1
        })
        .count();
    assert_eq!(
        colored_used, 1,
        "only the custom-instructions legend may be colored"
    );
    open_context(&mut app, false);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(!text.contains("Live source:"));
    assert!(!text.contains("Per-item costs"));
    for unsupported in ["Cache", "Savings", "Autocompaction buffer", "Suggestions"] {
        assert!(!text.contains(unsupported));
    }
}

#[test]
fn context_snapshot_fallback_invalid_and_over_limit_are_honest() {
    let mut app = measured_context_app();
    context_live(&mut app, 10, 0);
    context_snapshot(
        &mut app,
        40_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    open_context(&mut app, true);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Attribution snapshot"));
    assert!(text.contains("40,000/200,000"));
    assert!(text.contains("Live usage unavailable"));
    for (used, limit) in [(-1, 200_000), (1, -1), (0, 0)] {
        context_live(&mut app, used, limit);
        app.set_context_attribution(None);
        let text = terminal_text(&draw_startup(&app, 120, 60));
        assert!(
            text.contains("Context usage unavailable"),
            "{used}/{limit}: {text}"
        );
        assert!(!text.contains("⛁"));
    }
    context_live(&mut app, 300_000, 200_000);
    let terminal = draw_startup(&app, 120, 60);
    let text = terminal_text(&terminal);
    assert!(text.contains("300,000/200,000 tokens (150.0%)"));
    assert!(text.contains("Over limit"));
    assert!(buffer_rows(&terminal)
        .iter()
        .filter(|row| row.starts_with('⛁'))
        .all(|row| !row.chars().take(20).any(|glyph| glyph == '⛶')));
    context_live(&mut app, 0, 200_000);
    context_snapshot(&mut app, 0, 200_000, &[0, 0, 0, 0, 0]);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("MCP tool definitions: 0 tokens"));
    assert!(!text.contains("Breakdown unavailable"));
    for amounts in [&[-1, 0, 0, 0, 0][..], &[0, 0][..]] {
        context_snapshot(&mut app, 0, 200_000, amounts);
        let text = terminal_text(&draw_startup(&app, 120, 60));
        assert!(text.contains("Breakdown unavailable"));
        assert!(!text.contains("MCP tool definitions: 0"));
    }
}

fn context_grid_cells(terminal: &Terminal<TestBackend>) -> Vec<ratatui::buffer::Cell> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .filter(|row| {
            matches!(buffer[(0, *row)].symbol(), "⛁" | "⛀" | "⛶")
                && buffer[(1, *row)].symbol() == " "
                && matches!(buffer[(2, *row)].symbol(), "⛁" | "⛀" | "⛶")
        })
        .flat_map(|row| {
            (0..buffer.area.width)
                .step_by(2)
                .take_while(move |column| {
                    matches!(buffer[(*column, row)].symbol(), "⛁" | "⛀" | "⛶")
                })
                .map(move |column| buffer[(column, row)].clone())
        })
        .collect()
}

#[test]
fn context_rounds_used_cells_once_and_breaks_remainder_ties_in_palette_order() {
    for (width, used, amounts, colors) in [
        (
            80,
            103,
            [51, 51, 1, 0, 0],
            vec![palette::CONTEXT_CATEGORIES[0].1],
        ),
        (
            40,
            402,
            [201, 201, 0, 0, 0],
            vec![palette::CONTEXT_CATEGORIES[0].1],
        ),
        (
            80,
            260,
            [60, 60, 60, 60, 20],
            vec![
                palette::CONTEXT_CATEGORIES[0].1,
                palette::CONTEXT_CATEGORIES[1].1,
                palette::CONTEXT_CATEGORIES[2].1,
            ],
        ),
    ] {
        let mut app = measured_context_app();
        context_live(&mut app, used, 10_000);
        context_snapshot(&mut app, used, 10_000, &amounts);
        let terminal = draw_startup(&app, width, 60);
        let cells = context_grid_cells(&terminal);
        let actual: Vec<_> = cells
            .iter()
            .filter(|cell| cell.symbol() != "⛶")
            .map(|cell| cell.fg)
            .collect();
        assert_eq!(actual, colors, "width={width}");
        if width == 80 && used == 103 {
            assert!(terminal_text(&terminal).contains("Tool definitions: 1 tokens"));
        }
    }
}

#[test]
fn context_session_model_and_limit_changes_do_not_mix_snapshots() {
    let mut app = measured_context_app();
    app.set_session_id("first");
    context_live(&mut app, 40_000, 200_000);
    context_snapshot(
        &mut app,
        40_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    app.set_usage_metrics(picopilot::events::UsageMetricsSnapshot {
        total_nano_aiu: Some(2e9),
        total_premium_request_cost: 3.0,
        total_user_requests: 4,
        total_api_duration_ms: 500,
        current_model: Some("test-model".into()),
    });
    open_context(&mut app, true);
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("40,000/200,000"));
    app.set_session_id("second");
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Context usage unavailable"));
    assert!(!text.contains("40,000"));
    assert!(!text.contains("Session cost: 2.000"));
    let mut app = measured_context_app();
    app.apply(EventUpdate::ModelChanged {
        model: "new-model".into(),
    });
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Breakdown unavailable"));
    assert!(!text.contains("System instructions: 10,000"));
    context_snapshot(
        &mut app,
        40_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    assert!(
        terminal_text(&draw_startup(&app, 120, 60)).contains("System instructions: 10,000"),
        "a successful fresh fetch supplies the new breakdown even when the resolved ID differs"
    );
    let mut app = measured_context_app();
    context_live(&mut app, 40_000, 100_000);
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("Breakdown unavailable"));
    context_snapshot(
        &mut app,
        40_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    assert!(
        terminal_text(&draw_startup(&app, 120, 60)).contains("System instructions: 10,000"),
        "a fresh prompt limit need not equal the live context-window limit"
    );
    context_snapshot(
        &mut app,
        40_000,
        100_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("System instructions: 10,000"));
    app.set_model(Some("third-model".into()));
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("Breakdown unavailable"));
}

#[test]
fn context_refresh_failures_retain_values_and_idle_is_not_stale() {
    let mut app = measured_context_app();
    open_context(&mut app, true);
    app.apply(EventUpdate::Idle);
    assert!(!terminal_text(&draw_startup(&app, 120, 60)).contains("stale"));
    let entries_before = app.entries().len();
    app.apply(EventUpdate::ContextRefreshFailed);
    app.apply(EventUpdate::UsageMetricsRefreshFailed);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Attribution stale: refresh failed; retained last successful snapshot"));
    assert!(text.contains("Session usage stale: refresh failed"));
    assert!(text.contains("System instructions: 10,000"));
    assert!(text.contains("Session cost: 2.000"));
    context_live(&mut app, 50_000, 200_000);
    app.apply(EventUpdate::Idle);
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("Attribution stale"));
    context_snapshot(
        &mut app,
        50_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 20_000],
    );
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(!text.contains("Attribution stale"));
    assert!(text.contains("Session usage stale"));
    app.set_usage_metrics(picopilot::events::UsageMetricsSnapshot {
        total_nano_aiu: Some(3e9),
        total_premium_request_cost: 4.0,
        total_user_requests: 5,
        total_api_duration_ms: 600,
        current_model: Some("test-model".into()),
    });
    assert!(!terminal_text(&draw_startup(&app, 120, 60)).contains("stale"));
    app.apply(EventUpdate::ContextRefreshFailed);
    app.set_session_id("fresh-session");
    assert!(!terminal_text(&draw_startup(&app, 120, 60)).contains("stale"));
    assert_eq!(app.entries().len(), entries_before);
}

#[test]
fn context_all_exposes_source_availability_and_rejects_nonfinite_costs() {
    let mut app = measured_context_app();
    open_context(&mut app, true);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Category source total: 40,000"));
    context_snapshot(&mut app, 30_000, 100_000, &[5_000, 5_000, 5_000, 0, 15_000]);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Attribution source: 30,000/100,000"));
    assert!(text.contains("Source totals differ; live usage is authoritative"));
    assert!(text.contains("40,000/200,000 tokens (20.0%)"));
    assert!(text.contains("System instructions: 5,000"));
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
        app.set_usage_metrics(picopilot::events::UsageMetricsSnapshot {
            total_nano_aiu: Some(invalid),
            total_premium_request_cost: invalid,
            total_user_requests: 1,
            total_api_duration_ms: 10,
            current_model: Some("test-model".into()),
        });
        let text = terminal_text(&draw_startup(&app, 120, 60));
        assert!(text.contains("Session cost: unavailable"));
        assert!(text.contains("Premium request cost: unavailable"));
        assert!(!text.contains("NaN"));
        assert!(!text.contains("inf"));
    }
}

#[test]
fn context_accepts_resolved_models_and_stable_differing_source_limits() {
    for selected in ["auto", "provider/test-model"] {
        let mut app = measured_context_app();
        app.set_model(Some(selected.into()));
        context_snapshot(
            &mut app,
            40_000,
            180_000,
            &[10_000, 10_000, 10_000, 0, 10_000],
        );
        open_context(&mut app, true);
        for _ in 0..2 {
            context_live(&mut app, 40_000, 200_000);
            let text = terminal_text(&draw_startup(&app, 120, 60));
            assert!(
                text.contains("test-model · 40,000/200,000"),
                "{selected}: {text}"
            );
            assert!(text.contains("System instructions: 10,000"));
            assert!(text.contains("Attribution source: 40,000/180,000"));
            assert!(text.contains("Source totals differ"));
        }
    }
}

#[test]
fn context_missing_live_and_invalid_token_events_never_invent_live_usage() {
    let mut app = App::new(None);
    app.dismiss_startup_surface();
    open_context(&mut app, true);
    let valid: github_copilot_sdk::types::SessionEvent =
        serde_json::from_value(serde_json::json!({
            "id": "valid-usage", "timestamp": "2026-10-05T12:00:00Z", "type": "session.usage_info",
            "data": {"currentTokens": 50000, "tokenLimit": 200000, "messagesLength": 0}
        }))
        .unwrap();
    app.apply(picopilot::events::event_update(&valid).expect("valid SDK usage event"));
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("50,000/200,000"));
    app.set_session_id("decode-test");
    for value in [
        serde_json::Value::Null,
        serde_json::json!("NaN"),
        serde_json::json!(1.5),
    ] {
        let event: github_copilot_sdk::types::SessionEvent = serde_json::from_value(serde_json::json!({
            "id": "invalid-usage", "timestamp": "2026-10-05T12:00:00Z", "type": "session.usage_info",
            "data": {"currentTokens": value, "tokenLimit": 200000, "messagesLength": 0}
        })).unwrap();
        if let Some(update) = picopilot::events::event_update(&event) {
            app.apply(update);
        }
        let text = terminal_text(&draw_startup(&app, 120, 60));
        assert!(text.contains("Context usage unavailable"));
        assert!(!text.contains("0/200,000"));
    }
    context_snapshot(
        &mut app,
        40_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Attribution snapshot"));
    assert!(text.contains("Live usage unavailable"));
    assert!(text.contains("40,000/200,000"));
}

#[test]
fn context_responsive_states_preserve_proportions_styles_and_input() {
    for width in [20, 40, 79, 80, 120] {
        let mut app = measured_context_app();
        context_live(&mut app, 50_000, 200_000);
        open_context(&mut app, true);
        type_input(&mut app, "draft");
        let terminal = draw_startup(&app, width, 80);
        let grid = context_grid_cells(&terminal);
        assert_eq!(
            grid.iter().filter(|cell| cell.symbol() != "⛶").count(),
            if width < 80 { 6 } else { 25 },
            "rounded 25% width={width}"
        );
        assert!(
            grid.iter()
                .filter(|cell| cell.symbol() == "⛶")
                .all(|cell| cell.fg == palette::PROMPT_BORDER
                    && cell.modifier.contains(Modifier::DIM))
        );
        let rows = buffer_rows(&terminal);
        assert!(rows.iter().any(|row| row.contains("draft")));
        assert!(rows
            .iter()
            .all(|row| UnicodeWidthStr::width(row.as_str()) <= width as usize));
        context_live(&mut app, 20_000, 200_000);
        let terminal = draw_startup(&app, width, 80);
        let grid = context_grid_cells(&terminal);
        assert_eq!(
            grid.iter().filter(|cell| cell.symbol() != "⛶").count(),
            if width < 80 { 3 } else { 10 }
        );
        assert!(grid.iter().all(|cell| cell.fg
            == if cell.symbol() == "⛶" {
                palette::PROMPT_BORDER
            } else {
                palette::TEXT
            }));
        let terminal = draw_startup(&app, width, 8);
        assert!(terminal_text(&terminal).contains("draft"));
        app.open_tool_picker();
        let terminal = draw_startup(&app, width, 12);
        assert!(terminal_text(&terminal).contains("tools"));
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(terminal_text(&draw_startup(&app, width, 8)).contains("draft"));
        assert_eq!(app.input(), "draft");
    }
}

#[test]
fn context_neutral_usage_has_a_distinct_style_and_matching_legend() {
    for (scenario, neutral_cells) in [("missing", 20), ("conflict", 10), ("residual", 5)] {
        let mut app = measured_context_app();
        match scenario {
            "missing" => app.set_context_attribution(None),
            "conflict" => context_live(&mut app, 20_000, 200_000),
            _ => context_live(&mut app, 50_000, 200_000),
        }
        let terminal = draw_startup(&app, 120, 60);
        let neutral: Vec<_> = context_grid_cells(&terminal)
            .into_iter()
            .filter(|cell| cell.symbol() != "⛶" && cell.fg == palette::TEXT)
            .collect();
        assert_eq!(neutral.len(), neutral_cells, "{scenario}");
        assert!(neutral
            .iter()
            .all(|cell| !cell.modifier.contains(Modifier::DIM)));
        let legend = cell_at_text(&terminal, "⛁ Unattributed usage");
        assert_eq!(legend.fg, palette::TEXT);
        assert!(!legend.modifier.contains(Modifier::DIM));
        assert!(palette::CONTEXT_CATEGORIES
            .iter()
            .all(|(_, color)| *color != legend.fg));
    }
}

#[test]
fn context_ctrl_u_returns_to_default_and_unchanged_model_keeps_breakdown() {
    let mut app = measured_context_app();
    open_context(&mut app, true);
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("Source details"));
    app.apply(EventUpdate::ModelChanged {
        model: "test-model".into(),
    });
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("System instructions: 10,000"));
    assert_eq!(
        picopilot::tui::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)
        ),
        picopilot::tui::UiAction::LoadUsage
    );
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("System instructions: 10,000"));
    assert!(!text.contains("Source details"));
    assert!(!text.contains("Per-item costs"));
}

#[test]
fn context_exact_remainder_ties_put_measured_categories_before_neutral_residual() {
    for width in [20, 40, 80, 120] {
        let mut app = measured_context_app();
        context_live(&mut app, 300_000, 200_000);
        context_snapshot(&mut app, 40_000, 200_000, &[8_000, 8_000, 8_000, 0, 16_000]);
        let terminal = draw_startup(&app, width, 80);
        let grid = context_grid_cells(&terminal);
        assert!(grid.iter().all(|cell| cell.symbol() != "⛶"));
        let colors: Vec<_> = palette::CONTEXT_CATEGORIES
            .iter()
            .map(|(_, color)| *color)
            .chain(std::iter::once(palette::TEXT))
            .collect();
        let counts: Vec<_> = colors
            .iter()
            .map(|color| grid.iter().filter(|cell| cell.fg == *color).count())
            .collect();
        assert_eq!(
            counts,
            if width < 80 {
                vec![1, 1, 1, 0, 1, 21]
            } else {
                vec![3, 3, 3, 0, 5, 86]
            },
            "width={width}"
        );
    }
}

#[test]
fn context_all_explains_refresh_failure_even_without_retained_data() {
    let mut app = App::new(None);
    open_context(&mut app, true);
    app.apply(EventUpdate::ContextRefreshFailed);
    app.apply(EventUpdate::UsageMetricsRefreshFailed);
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Attribution refresh failed; no successful snapshot available"));
    assert!(text.contains("Session usage refresh failed; no successful metrics available"));
    assert!(!text.contains("stale"));
    app.set_context_attribution(None);
    assert!(!terminal_text(&draw_startup(&app, 120, 60)).contains("Attribution refresh failed"));
    app.set_session_id("new-session");
    assert!(!terminal_text(&draw_startup(&app, 120, 60)).contains("refresh failed"));
    assert!(app.entries().is_empty());
}

#[test]
fn context_model_reset_preserves_existing_compaction_warning_suppression() {
    let mut app = measured_context_app();
    context_live(&mut app, 195_000, 200_000);
    assert!(terminal_text(&draw_startup(&app, 120, 60)).contains("until auto-compact"));
    let mut compacted = app.status().context_attribution.as_ref().unwrap().clone();
    compacted.compactions = 3;
    app.set_context_attribution(Some(compacted));
    assert!(!terminal_text(&draw_startup(&app, 120, 60)).contains("until auto-compact"));
    app.apply(EventUpdate::ModelChanged {
        model: "new-model".into(),
    });
    let text = terminal_text(&draw_startup(&app, 120, 60));
    assert!(text.contains("Breakdown unavailable"));
    assert!(!text.contains("until auto-compact"));
}

#[test]
fn context_invalid_attribution_totals_duplicates_and_overflow_are_unavailable() {
    let mut app = measured_context_app();
    open_context(&mut app, true);
    for (total, limit) in [(-1, 200_000), (40_000, 0), (40_000, -1)] {
        context_snapshot(&mut app, total, limit, &[10_000, 10_000, 10_000, 0, 10_000]);
        let text = terminal_text(&draw_startup(&app, 120, 60));
        assert!(text.contains("Breakdown unavailable"));
        assert!(text.contains("Attribution total or limit invalid"));
        assert!(text.contains("40,000/200,000 tokens (20.0%)"));
    }
    context_snapshot(
        &mut app,
        40_000,
        200_000,
        &[10_000, 10_000, 10_000, 0, 10_000],
    );
    let mut duplicate = app.status().context_attribution.as_ref().unwrap().clone();
    duplicate.categories.push(duplicate.categories[0].clone());
    app.set_context_attribution(Some(duplicate));
    assert!(
        terminal_text(&draw_startup(&app, 120, 60)).contains("Category source total unavailable")
    );
    context_live(&mut app, i64::MAX, i64::MAX);
    context_snapshot(&mut app, i64::MAX, i64::MAX, &[i64::MAX, i64::MAX, 0, 0, 0]);
    let terminal = draw_startup(&app, 120, 60);
    assert!(terminal_text(&terminal).contains("Breakdown unavailable"));
    let grid = context_grid_cells(&terminal);
    assert_eq!(grid.len(), 200);
    assert!(grid
        .iter()
        .all(|cell| cell.symbol() != "⛶" && cell.fg == palette::TEXT));
}

#[test]
fn context_all_is_exposed_in_help_completion_and_argument_errors() {
    use clap::CommandFactory;
    let help = picopilot::config::AppConfig::command()
        .render_long_help()
        .to_string();
    assert!(help.contains("/context all"));
    let mut app = App::new(None);
    type_input(&mut app, "/context");
    assert!(terminal_text(&draw_startup(&app, 120, 22)).contains("all adds source details"));
    app.take_input();
    type_input(&mut app, "/context extra");
    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::LocalCommandError("Use /context or /context all.".into())
    );
}

#[test]
fn context_view_renders_measured_categories_and_live_usage_without_history() {
    use picopilot::events::UsageSnapshot;
    let mut app = measured_context_app();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    let text = terminal_text(&terminal);
    for expected in [
        "Context Usage",
        "40,000/200,000",
        "MCP tool definitions: 0",
        "Session usage",
        "Session cost: 2.000 AIU",
        "Requests: 4",
        "API time: 500 ms",
        "Compactions: 2",
        "Free space",
    ] {
        assert!(text.contains(expected), "missing {expected}");
    }
    assert_eq!(cell_at_text(&terminal, "⛁").fg, palette::PROMPT_BORDER);
    assert!(cell_at_text(&terminal, "Measured category snapshot")
        .modifier
        .contains(Modifier::ITALIC));
    assert!(app.entries().is_empty());
    app.apply(EventUpdate::Usage(UsageSnapshot {
        current_tokens: 50000,
        token_limit: 200000,
        messages: 5,
        conversation_tokens: None,
        system_tokens: None,
        tool_definitions_tokens: None,
    }));
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert!(terminal_text(&terminal).contains("50,000/200,000"));
}

#[test]
fn context_grid_uses_reference_breakpoints_and_preserves_constrained_input() {
    use picopilot::events::{
        ContextAttributionSnapshot, ContextCategorySnapshot, UsageMetricsSnapshot, UsageSnapshot,
    };
    for limit in [200_000, 1_000_000] {
        for width in [20, 40, 79, 80, 120] {
            let mut app = App::new(None);
            app.apply(EventUpdate::Usage(UsageSnapshot {
                current_tokens: limit / 5,
                token_limit: limit,
                messages: 1,
                conversation_tokens: None,
                system_tokens: None,
                tool_definitions_tokens: None,
            }));
            app.set_usage(
                UsageMetricsSnapshot {
                    total_nano_aiu: Some(1e9),
                    total_premium_request_cost: 1.0,
                    total_user_requests: 1,
                    total_api_duration_ms: 100,
                    current_model: Some("model".into()),
                },
                Some(ContextAttributionSnapshot {
                    model_id: "model".into(),
                    total_tokens: limit / 5,
                    prompt_token_limit: limit,
                    compactions: 0,
                    categories: [
                        ("System instructions", limit / 25),
                        ("Custom instructions", limit / 25),
                        ("Tool definitions", limit / 25),
                        ("MCP tool definitions", 0),
                        ("Messages and tool results", limit * 2 / 25),
                    ]
                    .into_iter()
                    .map(|(label, tokens)| ContextCategorySnapshot {
                        label: label.into(),
                        tokens,
                    })
                    .collect(),
                }),
            );
            let mut terminal = Terminal::new(TestBackend::new(width, 60)).unwrap();
            terminal
                .draw(|frame| picopilot::tui::draw(frame, &app))
                .unwrap();
            let rows = buffer_rows(&terminal);
            let grid: Vec<_> = rows
                .iter()
                .filter(|row| row.starts_with('⛁') || row.starts_with('⛀') || row.starts_with('⛶'))
                .filter(|row| row.chars().nth(1) == Some(' '))
                .filter(|row| row.chars().filter(|c| matches!(c, '⛁' | '⛀' | '⛶')).count() > 1)
                .collect();
            let (columns, height) = match (width < 80, limit >= 1_000_000) {
                (true, false) => (5, 5),
                (true, true) => (5, 10),
                (false, false) => (10, 10),
                (false, true) => (20, 10),
            };
            assert_eq!(grid.len(), height, "width={width} limit={limit}");
            if width >= 80 {
                let first = rows.iter().position(|row| row.starts_with('⛁')).unwrap();
                assert!(
                    rows[first].contains("model"),
                    "reference metadata belongs beside the wide grid"
                );
                for row in &rows[first..first + height] {
                    assert!(
                        row.starts_with('⛁') || row.starts_with('⛀') || row.starts_with('⛶'),
                        "legend displaced the grid: {row:?}"
                    );
                }
            }
            let mut used = 0;
            for row in &grid {
                let symbols: Vec<_> = row
                    .chars()
                    .take(columns * 2)
                    .filter(|c| matches!(c, '⛁' | '⛀' | '⛶'))
                    .collect();
                assert_eq!(symbols.len(), columns);
                used += symbols.iter().filter(|&&symbol| symbol != '⛶').count();
            }
            assert_eq!(
                used,
                columns * height / 5,
                "20% used grid at width={width} limit={limit}"
            );
            let buffer = terminal.backend().buffer();
            let grid_start = rows.iter().position(|row| row.starts_with('⛁')).unwrap();
            for y in grid_start..grid_start + height {
                for x in 0..columns * 2 {
                    assert_ne!(
                        buffer[(x as u16, y as u16)].fg,
                        palette::CYAN_FOR_SUBAGENTS_ONLY,
                        "measured-zero MCP must have no grid cells"
                    );
                }
            }
            let text = terminal_text(&terminal);
            assert!(text.contains("Session usage"));
            assert!(!text.contains("Autocompact buffer"));
            for (symbol, color) in [
                ("⛁ Custom", palette::CLAUDE),
                ("⛁ Tool", palette::INACTIVE),
                ("⛁ MCP", palette::CYAN_FOR_SUBAGENTS_ONLY),
                ("⛁ Messages", palette::PURPLE_FOR_SUBAGENTS_ONLY),
            ] {
                assert_eq!(cell_at_text(&terminal, symbol).fg, color);
            }
            type_input(&mut app, "draft");
            let mut short = Terminal::new(TestBackend::new(width, 8)).unwrap();
            short
                .draw(|frame| picopilot::tui::draw(frame, &app))
                .unwrap();
            assert!(terminal_text(&short).contains("draft"));
            assert_eq!(app.input(), "draft");
        }
    }
}

#[test]
fn context_scroll_is_bounded_and_picker_keys_take_precedence() {
    let mut app = measured_context_app();
    app.apply(EventUpdate::Banner {
        severity: picopilot::events::BannerSeverity::Warning,
        message: "return to chat marker".into(),
        url: None,
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert!(terminal_text(&terminal).contains("Context Usage"));
    for _ in 0..100 {
        picopilot::tui::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        terminal
            .draw(|frame| picopilot::tui::draw(frame, &app))
            .unwrap();
    }
    let bottom = terminal_text(&terminal);
    assert!(bottom.contains("Compactions: 2"));
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert_ne!(
        terminal_text(&terminal),
        bottom,
        "PageUp must respond immediately after reaching the bottom"
    );
    for _ in 0..100 {
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    }
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert!(terminal_text(&terminal).contains("Context Usage"));
    app.open_tool_picker();
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    let picker_top = terminal_text(&terminal);
    picopilot::tui::handle_key(
        &mut app,
        KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
    );
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert_ne!(
        terminal_text(&terminal),
        picker_top,
        "PageDown must page the picker"
    );
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !app.picker_is_open(),
        "Esc must cancel the active picker first"
    );
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert!(terminal_text(&terminal).contains("Context Usage"));
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .unwrap();
    assert!(terminal_text(&terminal).contains("return to chat marker"));
    assert!(!terminal_text(&terminal).contains("Context Usage"));
}

#[test]
fn context_partial_cells_use_reference_threshold_and_dim_free_legend() {
    use picopilot::events::{ContextAttributionSnapshot, ContextCategorySnapshot, UsageSnapshot};
    let mut app = measured_context_app();
    app.apply(EventUpdate::Usage(UsageSnapshot {
        current_tokens: 3500,
        token_limit: 100000,
        messages: 1,
        conversation_tokens: None,
        system_tokens: None,
        tool_definitions_tokens: None,
    }));
    app.set_context_attribution(Some(ContextAttributionSnapshot {
        model_id: "test-model".into(),
        total_tokens: 3500,
        prompt_token_limit: 100000,
        compactions: 0,
        categories: [
            ("System instructions", 699),
            ("Custom instructions", 700),
            ("Tool definitions", 1000),
            ("MCP tool definitions", 0),
            ("Messages and tool results", 1101),
        ]
        .into_iter()
        .map(|(label, tokens)| ContextCategorySnapshot {
            label: label.into(),
            tokens,
        })
        .collect(),
    }));
    let terminal = draw_startup(&app, 80, 35);
    assert!(
        buffer_rows(&terminal)[1].starts_with("⛀ ⛁ ⛁ ⛁ ⛶"),
        "round 3.5 used cells to 4: 699/1000 partial; 700/1000 filled; no extra ceil cell"
    );
    let free = cell_at_text(&terminal, "⛶ Free space");
    assert_eq!(free.fg, palette::PROMPT_BORDER);
    assert!(free.modifier.contains(Modifier::DIM));
    let value = cell_at_text(&terminal, "96,500 (96.5%)");
    assert_eq!(value.fg, palette::INACTIVE);
    assert!(value.modifier.contains(Modifier::DIM));
}

#[test]
fn footer_live_composition_updates_without_transcript_or_cursor_effects() {
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    type_input(&mut app, "draft");
    let before = draw_startup(&app, 80, 22);
    let row = row_containing(&before, "20.0%");
    let buffer = before.backend().buffer();
    let used: Vec<_> = (0..80)
        .filter(|&x| buffer[(x, row)].symbol() == "⛁")
        .map(|x| buffer[(x, row)].fg)
        .collect();
    assert_eq!(
        used,
        vec![
            palette::CONTEXT_CATEGORIES[0].1,
            palette::CONTEXT_CATEGORIES[1].1,
            palette::CONTEXT_CATEGORIES[2].1,
            palette::CONTEXT_CATEGORIES[4].1
        ]
    );
    assert_eq!(buffer_rows(&before)[row as usize].matches('⛶').count(), 16);
    let input_row = row_containing(&before, "❯ draft");
    let cursor = before.backend().buffer()[(7, input_row)].clone();
    assert!(cursor.modifier.contains(Modifier::REVERSED));
    app.take_screen_changes();
    app.apply(EventUpdate::Usage(picopilot::events::UsageSnapshot {
        current_tokens: 80000,
        token_limit: 200000,
        messages: 5,
        conversation_tokens: None,
        system_tokens: None,
        tool_definitions_tokens: None,
    }));
    let after = draw_startup(&app, 80, 22);
    assert!(terminal_text(&after).contains("40.0%"));
    assert_eq!(app.input(), "draft");
    assert_eq!(row_containing(&after, "❯ draft"), input_row);
    assert_eq!(after.backend().buffer()[(7, input_row)], cursor);
    assert!(app.take_screen_changes().is_empty());
}

#[test]
fn footer_transient_controls_and_emergency_resize_remain_usable() {
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    type_input(&mut app, "/con");
    let completion = draw_startup(&app, 40, 12);
    assert!(terminal_text(&completion).contains("20.0%"));
    assert!(terminal_text(&completion).contains("/context"));
    assert!(terminal_text(&completion).contains("Tab/Esc"));
    app.open_tool_picker();
    for height in [8, 12] {
        let picker = draw_startup(&app, 40, height);
        assert!(terminal_text(&picker).contains("20.0%"));
        assert!(terminal_text(&picker).contains("Enter/Esc"));
        assert!(terminal_text(&picker).contains('❯'));
        assert!(row_containing(&picker, "20.0%") > row_containing(&picker, "❯"));
    }
    let emergency = draw_startup(&app, 40, 3);
    assert!(!terminal_text(&emergency).contains("20.0%"));
    assert!(terminal_text(&emergency).contains('❯'));
    let restored = draw_startup(&app, 40, 8);
    assert!(terminal_text(&restored).contains("20.0%"));
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.add_user_message("work".into());
    let busy = draw_startup(&app, 22, 12);
    assert!(terminal_text(&busy).contains("20.0%"));
    assert!(terminal_text(&busy).contains("esc"));
    assert!(!buffer_rows(&busy)[row_containing(&busy, "20.0%") as usize].contains('⛁'));
}

#[test]
fn footer_availability_stale_over_limit_and_warning_contract() {
    use picopilot::events::UsageSnapshot;
    let mut app = App::new(None);
    assert!(terminal_text(&draw_startup(&app, 80, 22)).contains("/ for commands"));
    for (used, limit) in [(1, 0), (-1, 100)] {
        app.apply(EventUpdate::Usage(UsageSnapshot {
            current_tokens: used,
            token_limit: limit,
            messages: 0,
            conversation_tokens: None,
            system_tokens: None,
            tool_definitions_tokens: None,
        }));
        assert!(terminal_text(&draw_startup(&app, 80, 22)).contains("/ for commands"));
    }
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.apply(EventUpdate::ContextRefreshFailed);
    let stale = draw_startup(&app, 80, 22);
    assert!(terminal_text(&stale).contains("20.0% stale"));
    app.apply(EventUpdate::Idle);
    assert!(terminal_text(&draw_startup(&app, 80, 22)).contains("stale"));
    app.set_context_attribution(None);
    let neutral = draw_startup(&app, 80, 22);
    let row = row_containing(&neutral, "20.0%");
    assert!(!buffer_rows(&neutral)[row as usize].contains("stale"));
    for x in 0..80 {
        let cell = &neutral.backend().buffer()[(x, row)];
        if cell.symbol() == "⛁" {
            assert_eq!(cell.fg, palette::TEXT);
            assert!(!cell.modifier.contains(Modifier::DIM));
        }
    }
    app.apply(EventUpdate::Usage(UsageSnapshot {
        current_tokens: 300000,
        token_limit: 200000,
        messages: 0,
        conversation_tokens: None,
        system_tokens: None,
        tool_definitions_tokens: None,
    }));
    let over = draw_startup(&app, 120, 22);
    assert!(terminal_text(&over).contains("150.0% over"));
    assert!(terminal_text(&over).contains("0% until auto-compact"));
    let row = row_containing(&over, "150.0%");
    assert_eq!(buffer_rows(&over)[row as usize].matches('⛁').count(), 20);
    assert!(!buffer_rows(&over)[row as usize].contains('⛶'));
    app.set_session_id("new-session");
    assert!(!terminal_text(&draw_startup(&app, 80, 22)).contains("150.0%"));
}

#[test]
fn footer_preserves_approval_choices_and_complete_active_hints() {
    for live in [false, true] {
        let mut app = if live {
            measured_context_app()
        } else {
            App::new(None)
        };
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let (respond_to, _receiver) = tokio::sync::oneshot::channel();
        app.enqueue_approval(picopilot::permissions::ApprovalRequest {
            category: picopilot::permissions::ApprovalCategory::Shell,
            tool_name: "bash".into(),
            details: "rm -rf build".into(),
            respond_to,
        });
        for height in 5..=9 {
            let terminal = draw_startup(&app, 60, height);
            let rows = buffer_rows(&terminal);
            assert!(
                rows.iter()
                    .any(|row| row.contains('❯') && row.contains("Allow once")),
                "live={live} height={height}: {rows:?}"
            );
            if height == 5 {
                assert!(!terminal_text(&terminal).contains("20.0%"));
            }
        }
    }
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.add_user_message("work".into());
    for width in [16, 20, 21, 22] {
        let terminal = draw_startup(&app, width, 12);
        assert!(terminal_text(&terminal).contains("esc to interrupt"));
        assert_eq!(terminal_text(&terminal).contains("20.0%"), width >= 22);
    }
}

#[test]
fn footer_refresh_resets_rounding_and_warning_triggers_are_visible() {
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.apply(EventUpdate::Idle);
    assert!(!terminal_text(&draw_startup(&app, 80, 22)).contains("stale"));
    app.apply(EventUpdate::ContextRefreshFailed);
    context_snapshot(&mut app, 40000, 200000, &[10000, 10000, 10000, 0, 10000]);
    assert!(!terminal_text(&draw_startup(&app, 80, 22)).contains("stale"));
    context_live(&mut app, 80000, 200000);
    let terminal = draw_startup(&app, 80, 22);
    let row = row_containing(&terminal, "40.0%");
    let cells: Vec<_> = (0..80)
        .map(|x| &terminal.backend().buffer()[(x, row)])
        .filter(|cell| cell.symbol() == "⛁")
        .collect();
    assert_eq!(cells.len(), 8);
    assert_eq!(
        cells.iter().filter(|cell| cell.fg == palette::TEXT).count(),
        4
    );
    app.set_model(Some("changed".into()));
    let terminal = draw_startup(&app, 80, 22);
    let row = row_containing(&terminal, "40.0%");
    assert!((0..80)
        .filter(|&x| terminal.backend().buffer()[(x, row)].symbol() == "⛁")
        .all(|x| terminal.backend().buffer()[(x, row)].fg == palette::TEXT));
    context_snapshot(&mut app, 40000, 200000, &[10000, 10000, 10000, 0, 10000]);
    context_live(&mut app, 80000, 400000);
    let terminal = draw_startup(&app, 80, 22);
    let row = row_containing(&terminal, "20.0%");
    assert!((0..80)
        .filter(|&x| terminal.backend().buffer()[(x, row)].symbol() == "⛁")
        .all(|x| terminal.backend().buffer()[(x, row)].fg == palette::TEXT));
    context_live(&mut app, 179999, 200000);
    assert!(!terminal_text(&draw_startup(&app, 120, 22)).contains("until auto-compact"));
    context_live(&mut app, 180000, 200000);
    assert!(terminal_text(&draw_startup(&app, 120, 22)).contains("10% until auto-compact"));
    app.set_context_attribution(Some(picopilot::events::ContextAttributionSnapshot {
        model_id: "changed".into(),
        total_tokens: 180000,
        prompt_token_limit: 200000,
        categories: vec![],
        compactions: 3,
    }));
    assert!(!terminal_text(&draw_startup(&app, 120, 22)).contains("until auto-compact"));
    assert!(terminal_text(&draw_startup(&app, 120, 22)).contains("90.0%"));
    app.add_user_message("next".into());
    assert!(terminal_text(&draw_startup(&app, 120, 22)).contains("10% until auto-compact"));
}

#[test]
fn footer_missing_live_preserves_completion_picker_and_input_layout() {
    let mut app = App::new(None);
    type_input(&mut app, "/con");
    let terminal = draw_startup(&app, 40, 12);
    assert!(terminal_text(&terminal).contains("/context"));
    assert!(!terminal_text(&terminal).contains("Tab/Esc"));
    app.open_tool_picker();
    let terminal = draw_startup(&app, 40, 12);
    assert!(!terminal_text(&terminal).contains("/ for commands"));
    assert!(!terminal_text(&terminal).contains("Enter/Esc"));
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    picopilot::tui::handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    type_input(&mut app, "draft");
    context_live(&mut app, 40000, 200000);
    for height in [6, 7, 8] {
        let terminal = draw_startup(&app, 40, height);
        assert!(terminal_text(&terminal).contains("draft"));
        assert_eq!(terminal_text(&terminal).contains("20.0%"), height >= 8);
    }
}

#[test]
fn footer_constrained_models_and_sessions_keep_selected_controls() {
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.set_models(
        (0..8)
            .map(|index| github_copilot_sdk::types::Model {
                id: format!("model-{index}"),
                name: format!("Model {index}"),
                ..Default::default()
            })
            .collect(),
    );
    for _ in 0..6 {
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    let terminal = draw_startup(&app, 80, 8);
    assert!(terminal_text(&terminal).contains("Reasoning:"));
    assert!(terminal_text(&terminal).contains("Context:"));
    assert!(buffer_rows(&terminal)
        .iter()
        .any(|row| row.contains('❯') && row.contains("Model 6")));
    assert!(terminal_text(&terminal).contains("Left/Right"));
    app.set_sessions(vec![github_copilot_sdk::types::SessionMetadata {
        session_id: github_copilot_sdk::types::SessionId::from("saved"),
        summary: Some("Saved conversation".into()),
        start_time: "2026-10-05T12:00:00Z".into(),
        modified_time: "2026-10-05T12:00:00Z".into(),
        is_remote: false,
        client_name: None,
        last_client_name: None,
    }]);
    let terminal = draw_startup(&app, 80, 7);
    assert!(terminal_text(&terminal).contains("Updated"));
    assert!(buffer_rows(&terminal)
        .iter()
        .any(|row| row.contains('❯') && row.contains("Saved conversation")));
    assert!(terminal_text(&terminal).contains("20.0%"));
}

#[test]
fn footer_reuses_literal_reconciliation_and_rounding_expectations() {
    for (used, limit, amounts, expected) in [
        (
            20000,
            200000,
            [10000, 10000, 10000, 0, 10000],
            [0, 0, 0, 0, 0, 2],
        ),
        (
            50000,
            200000,
            [10000, 10000, 10000, 0, 10000],
            [1, 1, 1, 0, 1, 1],
        ),
        (103, 10000, [51, 51, 1, 0, 0], [0, 0, 0, 0, 0, 0]),
        (1500, 10000, [500, 500, 500, 0, 0], [1, 1, 1, 0, 0, 0]),
        (
            300000,
            200000,
            [8000, 8000, 8000, 0, 16000],
            [1, 1, 0, 0, 1, 17],
        ),
    ] {
        let mut app = measured_context_app();
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        context_live(&mut app, used, limit);
        context_snapshot(&mut app, amounts.iter().sum(), limit, &amounts);
        let terminal = draw_startup(&app, 80, 22);
        let row = row_containing(
            &terminal,
            &format!("{:.1}%", used as f64 * 100.0 / limit as f64),
        );
        let colors: Vec<_> = palette::CONTEXT_CATEGORIES
            .iter()
            .map(|category| category.1)
            .chain(std::iter::once(palette::TEXT))
            .collect();
        let counts: Vec<_> = colors
            .iter()
            .map(|color| {
                (0..80)
                    .filter(|&x| {
                        let cell = &terminal.backend().buffer()[(x, row)];
                        cell.symbol() == "⛁" && cell.fg == *color
                    })
                    .count()
            })
            .collect();
        assert_eq!(counts, expected, "used={used}");
        assert_eq!(
            buffer_rows(&terminal)[row as usize].matches('⛶').count(),
            20 - expected.iter().sum::<usize>()
        );
    }
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.set_session_id("no-live");
    context_snapshot(&mut app, 40000, 200000, &[10000, 10000, 10000, 0, 10000]);
    assert!(!terminal_text(&draw_startup(&app, 80, 22)).contains("20.0%"));
}

#[test]
fn footer_picker_and_completion_hints_fit_before_percentage() {
    for width in [16, 20, 21, 22] {
        let mut app = measured_context_app();
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        type_input(&mut app, "/con");
        let terminal = draw_startup(&app, width, 12);
        assert!(terminal_text(&terminal).contains("Tab/Esc"));
        assert!(terminal_text(&terminal).contains("20.0%"));
        app.open_tool_picker();
        let terminal = draw_startup(&app, width, 12);
        assert!(terminal_text(&terminal).contains("Enter/Esc"));
        assert!(terminal_text(&terminal).contains("20.0%"));
    }
}

#[test]
fn footer_active_hints_follow_busy_picker_and_completion_key_routing() {
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.add_user_message("work".into());
    let (respond_to, _receiver) = tokio::sync::oneshot::channel();
    app.enqueue_approval(picopilot::permissions::ApprovalRequest {
        category: picopilot::permissions::ApprovalCategory::Shell,
        tool_name: "bash".into(),
        details: "build".into(),
        respond_to,
    });
    let terminal = draw_startup(&app, 80, 9);
    assert!(terminal_text(&terminal).contains("Enter/Esc"));
    assert!(!terminal_text(&terminal).contains("esc to interrupt"));
    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        picopilot::tui::UiAction::Approval(picopilot::permissions::ApprovalDecision::Deny)
    );
    let mut app = measured_context_app();
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.add_user_message("work".into());
    app.open_tool_picker();
    assert!(!terminal_text(&draw_startup(&app, 80, 12)).contains("esc to interrupt"));
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    type_input(&mut app, "/con");
    let terminal = draw_startup(&app, 80, 12);
    assert!(terminal_text(&terminal).contains("Tab/Esc"));
    assert!(!terminal_text(&terminal).contains("esc to interrupt"));
    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input(), "/context");
    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::LoadUsageCommand
    );
    let mut raw = App::new(None);
    type_input(&mut raw, "/con");
    assert_eq!(
        picopilot::tui::handle_key(&mut raw, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::Send("/con".into())
    );
}

#[test]
fn context_busy_completion_redraw_and_escape_order_preserve_input_and_history() {
    for width in [20, 40, 79, 80, 120] {
        let mut app = measured_context_app();
        app.add_user_message("work".into());
        type_input(&mut app, "/con");
        let entries = app.entries().len();
        let mut terminal = Terminal::new(TestBackend::new(width, FIXED_LIVE_REGION_HEIGHT))
            .expect("test terminal");
        let mut screen = ScreenModel::default();
        draw_live_screen(&mut terminal, &app, &mut screen);
        let text = terminal_text(&terminal);
        let completion_label = if width == 20 {
            "  /conte…"
        } else {
            "  /context"
        };
        assert!(text.contains("Context Usage"));
        assert!(text.contains(completion_label));
        assert!(text.contains("Tab/Esc"));
        assert!(!text.contains("esc to interrupt"));
        let input_row = row_containing(&terminal, "❯ /con");
        let cursor = terminal.backend().buffer()[(6, input_row)].clone();
        assert!(cursor.modifier.contains(Modifier::REVERSED));
        let completion_row = row_containing(&terminal, completion_label);
        let footer_row = row_containing(&terminal, "Tab/Esc");
        assert!(input_row < completion_row && completion_row < footer_row);
        let free_cells = buffer_rows(&terminal)[footer_row as usize]
            .matches('⛶')
            .count();
        assert_eq!(free_cells, if width == 20 { 5 } else { 16 });
        let used_colors: Vec<_> = (0..width)
            .filter(|&column| terminal.backend().buffer()[(column, footer_row)].symbol() == "⛁")
            .map(|column| terminal.backend().buffer()[(column, footer_row)].fg)
            .collect();
        assert_eq!(
            used_colors,
            if width == 20 {
                vec![Color::Rgb(136, 136, 136)]
            } else {
                vec![
                    Color::Rgb(136, 136, 136),
                    Color::Rgb(215, 119, 87),
                    Color::Rgb(153, 153, 153),
                    Color::Rgb(147, 51, 234),
                ]
            }
        );
        for column in 0..width {
            let cell = &terminal.backend().buffer()[(column, footer_row)];
            if cell.symbol() == "⛶" {
                assert_eq!(cell.fg, Color::Rgb(136, 136, 136));
                assert!(cell.modifier.contains(Modifier::DIM));
            }
        }
        context_live(&mut app, 80000, 200000);
        draw_live_screen(&mut terminal, &app, &mut screen);
        assert!(buffer_rows(&terminal)[footer_row as usize].contains("40.0%"));
        assert_eq!(row_containing(&terminal, "❯ /con"), input_row);
        assert_eq!(terminal.backend().buffer()[(6, input_row)], cursor);
        assert_eq!(app.entries().len(), entries);
        assert_eq!(app.input(), "/con");

        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        draw_live_screen(&mut terminal, &app, &mut screen);
        assert!(!terminal_text(&terminal).contains("Context Usage"));
        assert!(terminal_text(&terminal).contains(completion_label));
        let footer_row = row_containing(&terminal, "Tab/Esc");
        assert!(buffer_rows(&terminal)[footer_row as usize].contains("40.0%"));
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        draw_live_screen(&mut terminal, &app, &mut screen);
        assert!(!terminal_text(&terminal).contains(completion_label));
        assert!(terminal_text(&terminal).contains("esc to interrupt"));
        assert_eq!(terminal_text(&terminal).contains("40.0%"), width != 20);
        assert_eq!(app.input(), "/con");
        assert_eq!(app.entries().len(), entries);
    }
}

fn draw_startup(app: &App, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| picopilot::tui::draw(frame, app))
        .expect("startup frame should draw");
    terminal
}

fn draw_live_screen(terminal: &mut Terminal<TestBackend>, app: &App, screen: &mut ScreenModel) {
    terminal
        .draw(|frame| {
            picopilot::tui::draw_with_screen_for_platform(
                frame,
                app,
                screen,
                Platform {
                    is_windows: false,
                    wt_session: false,
                },
                0,
            )
        })
        .expect("live screen frame should draw");
}

#[test]
fn startup_surface_renders_the_authoritative_fixed_artwork_without_widening_for_live_values() {
    let app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let terminal = draw_startup(&app, 69, 24);
    let mut expected = [
        "┌───────────────────────────────────────────────────────────────────┐",
        "│ PICOPILOT.EXE                                                     │",
        "│                                                                   │",
        "│ > INITIALIZING SYSTEM... Version: v0.1.0                          │",
        "│ > LOADING NEURAL MODULES... Project: picopilot                    │",
        "│ > BYPASSING SECURITY... Tools: 7                                  │",
        "│ > ACCESS GRANTED.                                                 │",
        "│                                                                   │",
        "│  ██████╗ ██╗ ██████╗ ██████╗ ██████╗ ██╗██╗      ██████╗ ████████╗│",
        "│  ██╔══██╗██║██╔════╝██╔═══██╗██╔══██╗██║██║     ██╔═══██╗╚══██╔══╝│",
        "│  ██████╔╝██║██║     ██║   ██║██████╔╝██║██║     ██║   ██║   ██║   │",
        "│  ██╔═══╝ ██║██║     ██║   ██║██╔═══╝ ██║██║     ██║   ██║   ██║   │",
        "│  ██║     ██║╚██████╗╚██████╔╝██║     ██║███████╗╚██████╔╝   ██║   │",
        "│  ╚═╝     ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚══════╝ ╚═════╝    ╚═╝   │",
        "└───────────────────────────────────────────────────────────────────┘",
    ]
    .map(str::to_string);
    expected[3] = format!(
        "│ > INITIALIZING SYSTEM... Version: v{}                          │",
        env!("CARGO_PKG_VERSION")
    );
    expected[4] =
        "│ > LOADING NEURAL MODULES... Project: picopilot                    │".to_string();
    expected[5] = format!(
        "│ > BYPASSING SECURITY... Tools: {:<35}│",
        app.toolset().len()
    );

    assert_eq!(&buffer_rows(&terminal)[..expected.len()], expected);
    let buffer = terminal.backend().buffer();
    for row in 0..expected.len() as u16 {
        assert_eq!(
            buffer[(0, row)].symbol(),
            if row == 0 {
                "┌"
            } else if row == expected.len() as u16 - 1 {
                "└"
            } else {
                "│"
            }
        );
        assert_eq!(
            buffer[(68, row)].symbol(),
            if row == 0 {
                "┐"
            } else if row == expected.len() as u16 - 1 {
                "┘"
            } else {
                "│"
            }
        );
    }

    let long_project = App::new_with_working_directory(
        None,
        std::path::Path::new("/workspace/a-project-name-that-cannot-fit-inside-the-fixed-artwork"),
    );
    let long_terminal = draw_startup(&long_project, 69, 24);
    for row in 0..expected.len() as u16 {
        assert_eq!(buffer_row_display_width(&long_terminal, row), 69);
        assert_eq!(
            long_terminal.backend().buffer()[(0, row)].symbol(),
            buffer[(0, row)].symbol()
        );
        assert_eq!(
            long_terminal.backend().buffer()[(68, row)].symbol(),
            buffer[(68, row)].symbol()
        );
    }
    let long_project_row = &buffer_rows(&long_terminal)[4];
    assert!(long_project_row.contains("Project: "));
    assert!(long_project_row.contains("..."));
}

#[test]
fn startup_artwork_keeps_the_fixed_frame_for_multiline_wide_project_names() {
    let project = App::new_with_working_directory(
        None,
        std::path::Path::new(
            "/workspace/project\n\u{754c}e\u{301}-name-that-must-be-clipped-inside-the-fixed-artwork",
        ),
    );
    let terminal = draw_startup(&project, 69, 24);
    let rows = buffer_rows(&terminal);
    let artwork_rows = &rows[..15];

    assert_eq!(artwork_rows.len(), 15);
    for (row, rendered) in artwork_rows.iter().enumerate() {
        assert_eq!(buffer_row_display_width(&terminal, row as u16), 69);
        assert_eq!(
            terminal.backend().buffer()[(0, row as u16)].symbol(),
            if row == 0 {
                "┌"
            } else if row == 14 {
                "└"
            } else {
                "│"
            }
        );
        assert_eq!(
            terminal.backend().buffer()[(68, row as u16)].symbol(),
            if row == 0 {
                "┐"
            } else if row == 14 {
                "┘"
            } else {
                "│"
            }
        );
        assert!(!rendered.contains('\n'));
    }

    assert!(artwork_rows[4].contains("Project: project \u{754c} e\u{301}"));
    assert!(artwork_rows[4].contains("..."));
}

#[test]
fn interactive_startup_fits_full_artwork_before_the_prompt() {
    let app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let terminal = draw_startup(&app, 80, FIXED_LIVE_REGION_HEIGHT);
    let rows = buffer_rows(&terminal);
    let mut expected = [
        "┌───────────────────────────────────────────────────────────────────┐",
        "│ PICOPILOT.EXE                                                     │",
        "│                                                                   │",
        "│ > INITIALIZING SYSTEM... Version: v0.1.0                          │",
        "│ > LOADING NEURAL MODULES... Project: picopilot                    │",
        "│ > BYPASSING SECURITY... Tools: 7                                  │",
        "│ > ACCESS GRANTED.                                                 │",
        "│                                                                   │",
        "│  ██████╗ ██╗ ██████╗ ██████╗ ██████╗ ██╗██╗      ██████╗ ████████╗│",
        "│  ██╔══██╗██║██╔════╝██╔═══██╗██╔══██╗██║██║     ██╔═══██╗╚══██╔══╝│",
        "│  ██████╔╝██║██║     ██║   ██║██████╔╝██║██║     ██║   ██║   ██║   │",
        "│  ██╔═══╝ ██║██║     ██║   ██║██╔═══╝ ██║██║     ██║   ██║   ██║   │",
        "│  ██║     ██║╚██████╗╚██████╔╝██║     ██║███████╗╚██████╔╝   ██║   │",
        "│  ╚═╝     ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚══════╝ ╚═════╝    ╚═╝   │",
        "└───────────────────────────────────────────────────────────────────┘",
    ]
    .map(str::to_string);
    expected[3] = format!(
        "│ > INITIALIZING SYSTEM... Version: v{}                          │",
        env!("CARGO_PKG_VERSION")
    );
    expected[5] = format!(
        "│ > BYPASSING SECURITY... Tools: {:<35}│",
        app.toolset().len()
    );

    for (rendered, expected) in rows.iter().zip(expected.iter()).take(expected.len()) {
        assert!(
            rendered.starts_with(expected),
            "expected startup artwork row {expected:?}, got {rendered:?}"
        );
    }
    assert_eq!(rows[expected.len()], " ".repeat(80));
    assert!(rows[expected.len() + 1].contains('─'));
}

#[test]
fn initial_frame_shows_the_picopilot_startup_surface_without_transcript_entries() {
    let app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let terminal = draw_startup(&app, 80, 14);

    assert!(row_containing(&terminal, "Version") < row_containing(&terminal, "Picopilot"));
    assert_eq!(
        row_containing(&terminal, "Picopilot"),
        row_containing(&terminal, "Model")
    );
    assert!(row_containing(&terminal, "Model") < row_containing(&terminal, "Project"));
    assert_eq!(buffer_rows(&terminal)[4], " ".repeat(80));
    assert!(buffer_rows(&terminal)[5].contains('─'));
    assert_eq!(app.entries(), &[]);
}

#[test]
fn typing_slash_dismisses_startup_surface_while_showing_command_completion() {
    let mut app = App::new(None);

    assert_eq!(
        picopilot::tui::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
        ),
        picopilot::tui::UiAction::None
    );
    assert_eq!(app.input(), "/");

    let terminal = draw_startup(&app, 80, 14);
    let output = terminal_text(&terminal);
    assert!(!output.contains("PICOPILOT.EXE"));
    assert!(!output.contains("Picopilot"));
    assert!(output.contains("/fleet"));
    assert!(output.contains("/resume"));
    assert!(output.contains("/status"));
    assert!(output.contains("/context"));
}

#[test]
fn model_picker_shows_the_reasoning_effort_selected_with_left_arrow() {
    let mut app = App::new(None);
    app.set_models(vec![github_copilot_sdk::types::Model {
        id: "gpt-5".to_string(),
        name: "GPT-5".to_string(),
        supported_context_tiers: Some(vec!["default".to_string()]),
        supported_reasoning_efforts: Some(vec!["low".to_string(), "high".to_string()]),
        ..Default::default()
    }]);

    picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));

    let terminal = draw_startup(&app, 80, 14);
    let output = terminal_text(&terminal);
    assert!(output.contains("Reasoning: low"));
    assert!(output.contains("Left/Right to adjust"));
}

#[test]
fn startup_artwork_uses_warm_accent_muted_structure_and_readable_dynamic_values() {
    let app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let terminal = draw_startup(&app, 69, 24);
    let buffer = terminal.backend().buffer();

    assert_eq!(buffer[(0, 0)].fg, palette::CLAUDE);
    assert_eq!(cell_at_text(&terminal, "PICOPILOT.EXE").fg, palette::CLAUDE);
    assert_eq!(cell_at_text(&terminal, ">").fg, palette::CLAUDE);
    assert_eq!(
        cell_at_text(&terminal, "INITIALIZING SYSTEM...").fg,
        palette::INACTIVE
    );
    assert_eq!(cell_at_text(&terminal, "v0.1.0").fg, palette::TEXT);
    assert_eq!(cell_at_text(&terminal, "picopilot").fg, palette::TEXT);
    assert_eq!(cell_at_text(&terminal, "7").fg, palette::TEXT);
    assert_eq!(buffer[(1, 2)].fg, palette::SUBTLE);
    assert_eq!(buffer[(1, 8)].fg, palette::CLAUDE);
}

#[test]
fn accepted_submission_dismisses_the_startup_surface_but_rejected_input_keeps_it() {
    let mut accepted = App::new(None);
    type_input(&mut accepted, "hello");
    assert!(matches!(
        picopilot::tui::handle_key(
            &mut accepted,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ),
        picopilot::tui::UiAction::Send(_)
    ));
    let mut accepted_terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");
    accepted_terminal
        .draw(|frame| picopilot::tui::draw(frame, &accepted))
        .expect("accepted frame should draw");
    assert!(!terminal_text(&accepted_terminal).contains("Picopilot"));

    let mut rejected = App::new(None);
    for character in "/status extra".chars() {
        picopilot::tui::handle_key(
            &mut rejected,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
        );
    }
    assert!(matches!(
        picopilot::tui::handle_key(
            &mut rejected,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ),
        picopilot::tui::UiAction::LocalCommandError(_)
    ));
    let mut rejected_terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");
    rejected_terminal
        .draw(|frame| picopilot::tui::draw(frame, &rejected))
        .expect("rejected frame should draw");
    assert!(!terminal_text(&rejected_terminal).contains("Picopilot"));
}

#[test]
fn empty_enter_keeps_the_startup_surface_without_history_or_screen_changes() {
    let mut app = App::new(None);
    let before = draw_startup(&app, 80, 14);
    assert!(terminal_text(&before).contains("Picopilot"));
    assert!(app.take_screen_changes().is_empty());

    assert_eq!(
        picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        picopilot::tui::UiAction::None
    );

    assert!(app.entries().is_empty());
    assert!(app.take_screen_changes().is_empty());
    assert!(terminal_text(&draw_startup(&app, 80, 14)).contains("Picopilot"));
}

#[test]
fn startup_surface_reflows_orders_metadata_and_bounds_overflow() {
    let app = App::new_with_working_directory(
        Some("a very long unknown model label".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let wide = draw_startup(&app, 120, 14);
    let identity_row = row_containing(&wide, "Picopilot");
    assert_eq!(identity_row, row_containing(&wide, "Model:"));
    assert!(row_containing(&wide, "Version:") < identity_row);
    assert!(row_containing(&wide, "Project:") > identity_row);
    assert!(row_containing(&wide, "Tools:") > row_containing(&wide, "Project:"));

    let narrow = draw_startup(&app, 20, 14);
    assert!(row_containing(&narrow, "Picopilot") < row_containing(&narrow, "Version:"));
    assert!(row_containing(&narrow, "Version:") < row_containing(&narrow, "Model:"));
    assert!(row_containing(&narrow, "Model:") < row_containing(&narrow, "more in /status"));
}

#[test]
fn startup_surface_keeps_highest_priority_metadata_before_the_overflow_hint() {
    let directory =
        std::env::temp_dir().join(format!("picopilot-startup-pressure-{}", std::process::id()));
    let skill_directory = directory
        .join(".agents")
        .join("skills")
        .join("release-check");
    std::fs::create_dir_all(&skill_directory).expect("skill directory");
    std::fs::write(
        skill_directory.join("SKILL.md"),
        "---\nname: release-check\ndescription: Release validation\n---\n",
    )
    .expect("skill fixture");
    let catalog = picopilot::skills::SkillCatalog::discover(&directory);
    let mut app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    app.set_toolset(picopilot::toolset::Toolset::shell_only());
    app.set_skill_catalog(catalog.clone());
    app.set_skill_selection(picopilot::skills::SkillSelection::from_names(
        &catalog,
        ["release-check"],
    ));
    let terminal = draw_startup(&app, 20, 10);

    assert!(terminal_text(&terminal).contains("Version"));
    assert!(terminal_text(&terminal).contains("Model"));
    assert!(!terminal_text(&terminal).contains("Project"));
    assert!(!terminal_text(&terminal).contains("Tools"));
    assert!(!terminal_text(&terminal).contains("Skills"));
    assert!(terminal_text(&terminal).contains("more in /status"));
    assert!(row_containing(&terminal, "Version:") < row_containing(&terminal, "Model:"));
    assert!(row_containing(&terminal, "Model:") < row_containing(&terminal, "more in /status"));
    let rows = buffer_rows(&terminal);
    let hint_row = row_containing(&terminal, "more in /status") as usize;
    assert_eq!(
        rows[hint_row + 1],
        " ".repeat(20),
        "exactly one blank row should separate the constrained surface from the prompt"
    );
    assert!(
        rows[hint_row + 2].contains('─'),
        "the prompt border should immediately follow the single blank row"
    );
    let overflow = cell_at_text(&terminal, "more in /status");
    assert_eq!(overflow.fg, palette::SUBTLE);
    assert!(overflow.modifier.contains(Modifier::DIM));

    std::fs::remove_dir_all(directory).expect("skill fixture cleanup");
}

#[test]
fn startup_surface_uses_the_only_available_row_for_the_overflow_hint() {
    let app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let terminal = draw_startup(&app, 20, 5);
    let output = terminal_text(&terminal);

    assert!(output.contains("more in /status"));
    assert!(!output.contains("Version:"));
    assert!(!output.contains("Model:"));
    assert!(!output.contains("Project:"));
    let overflow = cell_at_text(&terminal, "more in /status");
    assert_eq!(overflow.fg, palette::SUBTLE);
    assert!(overflow.modifier.contains(Modifier::DIM));
}

#[test]
fn startup_surface_uses_display_model_label_active_counts_and_measured_layouts() {
    let mut app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    app.preload_models(vec![github_copilot_sdk::types::Model {
        id: "gpt-5".to_string(),
        name: "GPT-5 for Teams".to_string(),
        ..Default::default()
    }]);
    app.set_toolset(picopilot::toolset::Toolset::shell_only());

    let wide = draw_startup(&app, 80, 14);
    assert_eq!(cell_at_text(&wide, "[pi]").fg, palette::CLAUDE);
    assert_eq!(cell_at_text(&wide, "Picopilot").fg, palette::CLAUDE);
    assert_eq!(cell_at_text(&wide, "Model:").fg, palette::SUBTLE);
    assert_eq!(cell_at_text(&wide, "GPT-5 for Teams").fg, palette::TEXT);
    assert!(terminal_text(&wide).contains("Tools: 1"));

    let narrow = draw_startup(&app, 3, 14);
    assert!(!terminal_text(&narrow).contains("[pi]"));
    assert!(terminal_text(&narrow).contains("Pic"));
}

#[test]
fn startup_surface_shows_all_available_metadata_in_canonical_order() {
    let directory =
        std::env::temp_dir().join(format!("picopilot-startup-metadata-{}", std::process::id()));
    let skill_directory = directory
        .join(".agents")
        .join("skills")
        .join("release-check");
    std::fs::create_dir_all(&skill_directory).expect("skill directory");
    std::fs::write(
        skill_directory.join("SKILL.md"),
        "---\nname: release-check\ndescription: Release validation\n---\n",
    )
    .expect("skill fixture");

    let catalog = picopilot::skills::SkillCatalog::discover(&directory);
    let mut app = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    app.preload_models(vec![github_copilot_sdk::types::Model {
        id: "gpt-5".to_string(),
        name: "GPT-5 for Teams".to_string(),
        ..Default::default()
    }]);
    app.set_toolset(picopilot::toolset::Toolset::shell_only());
    app.set_skill_catalog(catalog.clone());
    app.set_skill_selection(picopilot::skills::SkillSelection::from_names(
        &catalog,
        ["release-check"],
    ));
    let terminal = draw_startup(&app, 100, 14);

    let expected = [
        "Version: v0.1.0",
        "Model: GPT-5 for Teams",
        "Project: picopilot",
        "Tools: 1",
        "Skills: 1",
    ];
    let output = terminal_text(&terminal);
    for value in expected {
        assert!(
            output.contains(value),
            "expected startup metadata {value:?}"
        );
    }
    assert!(row_containing(&terminal, "Version:") < row_containing(&terminal, "Model:"));
    assert!(row_containing(&terminal, "Model:") < row_containing(&terminal, "Project:"));
    assert!(row_containing(&terminal, "Project:") < row_containing(&terminal, "Tools:"));
    assert!(row_containing(&terminal, "Tools:") < row_containing(&terminal, "Skills:"));

    std::fs::remove_dir_all(directory).expect("skill fixture cleanup");
}

#[test]
fn startup_surface_reflows_from_two_columns_based_on_metadata_width() {
    let short = App::new_with_working_directory(
        Some("gpt-5".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let long = App::new_with_working_directory(
        Some("a model label that exceeds the available two column width".to_string()),
        std::path::Path::new("/workspace/picopilot"),
    );
    let short_terminal = draw_startup(&short, 40, 14);
    let long_terminal = draw_startup(&long, 40, 14);

    assert_eq!(
        row_containing(&short_terminal, "Picopilot"),
        row_containing(&short_terminal, "Model:")
    );
    assert!(
        row_containing(&long_terminal, "Picopilot") < row_containing(&long_terminal, "Version:")
    );
    assert!(row_containing(&long_terminal, "Version:") < row_containing(&long_terminal, "Model:"));
}

#[test]
fn startup_surface_omits_unavailable_metadata_and_keeps_canonical_remaining_order() {
    let mut app = App::new_with_working_directory(None, std::path::Path::new("/"));
    app.set_toolset(picopilot::toolset::Toolset::empty());
    let terminal = draw_startup(&app, 80, 14);
    let output = terminal_text(&terminal);

    assert!(output.contains("Version: v0.1.0"));
    assert!(!output.contains("Model:"));
    assert!(!output.contains("Project:"));
    assert!(!output.contains("Tools:"));
    assert!(!output.contains("Skills:"));

    let mut app =
        App::new_with_working_directory(None, std::path::Path::new("/workspace/picopilot"));
    app.set_toolset(picopilot::toolset::Toolset::empty());
    let terminal = draw_startup(&app, 80, 14);
    assert!(row_containing(&terminal, "Version:") < row_containing(&terminal, "Project:"));
    assert!(!terminal_text(&terminal).contains("Model:"));
    assert!(!terminal_text(&terminal).contains("Tools:"));
    assert!(!terminal_text(&terminal).contains("Skills:"));
}

#[test]
fn startup_surface_shows_a_fixed_nonzero_selected_skill_count() {
    let directory =
        std::env::temp_dir().join(format!("picopilot-startup-skills-{}", std::process::id()));
    let skill_directory = directory
        .join(".agents")
        .join("skills")
        .join("release-check");
    std::fs::create_dir_all(&skill_directory).expect("skill directory");
    std::fs::write(
        skill_directory.join("SKILL.md"),
        "---\nname: release-check\ndescription: Release validation\n---\n",
    )
    .expect("skill fixture");

    let catalog = picopilot::skills::SkillCatalog::discover(&directory);
    let mut app = App::new_with_working_directory(Some("gpt-5".to_string()), &directory);
    app.set_toolset(picopilot::toolset::Toolset::shell_only());
    app.set_skill_catalog(catalog.clone());
    app.set_skill_selection(picopilot::skills::SkillSelection::from_names(
        &catalog,
        ["release-check"],
    ));
    let terminal = draw_startup(&app, 100, 14);

    assert!(terminal_text(&terminal).contains("Skills: 1"));
    std::fs::remove_dir_all(directory).expect("skill fixture cleanup");
}

#[test]
fn startup_surface_wraps_unicode_values_and_reflows_on_resize() {
    let app = App::new_with_working_directory(
        Some("1234567890123e\u{301}👩‍💻ZZ".to_string()),
        std::path::Path::new("/workspace/very-long-project-name"),
    );
    let mut terminal = Terminal::new(TestBackend::new(20, 30)).expect("test terminal");
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("narrow startup frame should draw");
    let narrow = buffer_rows(&terminal);
    let model_rows = narrow
        .iter()
        .filter(|row| row.contains("Model:") || row.contains("e\u{301}") || row.contains("👩‍💻"))
        .collect::<Vec<_>>();
    assert!(narrow
        .iter()
        .enumerate()
        .filter(|(_, row)| row.contains("Model:") || row.contains("e\u{301}") || row.contains("👩‍💻"))
        .all(|(row, _)| buffer_row_display_width(&terminal, row as u16) <= 20));
    assert!(model_rows.iter().any(|row| row.contains("e\u{301}")));
    assert!(model_rows.iter().any(|row| row.contains("👩‍💻")));
    assert!(model_rows
        .iter()
        .all(|row| !row.contains('\u{301}') || row.contains("e\u{301}")));
    assert!(model_rows
        .iter()
        .all(|row| !row.contains('\u{200d}') || row.contains("👩‍💻")));
    let continuation = model_rows
        .iter()
        .find(|row| row.contains("👩‍💻"))
        .expect("ZWJ emoji should render on a continuation row");
    assert!(continuation.starts_with("       "));
    let emoji_cell = cell_at_text(&terminal, "👩‍💻");
    assert_eq!(emoji_cell.symbol(), "👩‍💻");
    assert_eq!(emoji_cell.fg, palette::TEXT);

    terminal
        .resize(ratatui::layout::Rect::new(0, 0, 120, 18))
        .expect("resize");
    terminal.backend_mut().resize(120, 18);
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("wide startup frame should draw");
    assert_eq!(
        row_containing(&terminal, "Picopilot"),
        row_containing(&terminal, "Model:")
    );
}

#[test]
fn accepted_startup_inputs_dismiss_and_rejected_or_quit_paths_do_not_create_history() {
    for (input, expected) in [
        ("/resume", picopilot::tui::UiAction::LoadSessions),
        ("/status", picopilot::tui::UiAction::LoadStatus),
        ("/context", picopilot::tui::UiAction::LoadUsageCommand),
        (
            "/fleet inspect",
            picopilot::tui::UiAction::StartFleet("inspect".to_string()),
        ),
    ] {
        let mut app = App::new(None);
        type_input(&mut app, input);
        assert_eq!(
            picopilot::tui::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            expected
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");
        terminal
            .draw(|frame| picopilot::tui::draw(frame, &app))
            .expect("post-submit draw");
        assert!(!terminal_text(&terminal).contains("Picopilot"));
        assert!(app.entries().is_empty());
    }

    let mut rejected = App::new(None);
    for character in "/context extra".chars() {
        picopilot::tui::handle_key(
            &mut rejected,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
        );
    }
    assert!(matches!(
        picopilot::tui::handle_key(
            &mut rejected,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ),
        picopilot::tui::UiAction::LocalCommandError(_)
    ));
    let mut empty_fleet = App::new(None);
    type_input(&mut empty_fleet, "/fleet   ");
    assert_eq!(
        picopilot::tui::handle_key(
            &mut empty_fleet,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ),
        picopilot::tui::UiAction::None
    );
    assert!(!terminal_text(&draw_startup(&empty_fleet, 80, 14)).contains("Picopilot"));
    let mut quit = App::new(None);
    let mut before_quit = draw_startup(&quit, 80, 14);
    assert!(terminal_text(&before_quit).contains("Picopilot"));
    assert_eq!(
        picopilot::tui::handle_key(
            &mut quit,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        picopilot::tui::UiAction::Quit
    );
    quit.quit();
    assert!(quit.should_quit());
    cleanup_after_quit(&mut before_quit).expect("quit cleanup should clear the live terminal");
    assert!(!terminal_text(&before_quit).contains("Picopilot"));
    assert!(quit.entries().is_empty());
    assert!(quit.take_screen_changes().is_empty());
}

#[test]
fn startup_surface_is_not_restored_for_new_or_resumed_conversations() {
    let mut app = App::new(None);
    app.reset_for_new_conversation();
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("new conversation frame should draw");
    assert!(!terminal_text(&terminal).contains("Picopilot"));

    let mut resumed = App::new(None);
    resumed.replace_history(&[]);
    terminal
        .draw(|frame| picopilot::tui::draw(frame, &resumed))
        .expect("resumed frame should draw");
    assert!(!terminal_text(&terminal).contains("Picopilot"));
    assert_eq!(resumed.entries(), &[]);
}

#[test]
fn empty_prompt_advertises_commands_and_question_mark_remains_input() {
    let mut app = App::new(None);
    app.reset_for_new_conversation();
    let mut terminal = Terminal::new(TestBackend::new(80, 30)).expect("test terminal");

    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("prompt should render");
    assert!(terminal_text(&terminal).contains("/ for commands"));
    assert!(!terminal_text(&terminal).contains("? for shortcuts"));

    assert_eq!(
        picopilot::tui::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
        ),
        picopilot::tui::UiAction::None
    );
    assert_eq!(app.input(), "?");
}

#[test]
fn live_assistant_activity_is_rendered_before_its_current_response() {
    let mut app = App::new(None);
    app.reset_for_new_conversation();
    app.set_spinner_override(Some("Thinking".to_string()));
    app.add_user_message("status ordering".to_string());
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-live".to_string(),
        content: "current response".to_string(),
        agent_id: None,
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 30)).expect("test terminal");

    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("live assistant should render");

    assert!(row_containing(&terminal, "Thinking") < row_containing(&terminal, "current response"));
}

#[test]
fn live_screen_renders_activity_before_live_assistant_and_clears_it_when_terminal() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");

    app.reset_for_new_conversation();
    app.set_spinner_override(Some("Thinking".to_string()));
    app.add_user_message("status ordering".to_string());
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-live".to_string(),
        content: "current response".to_string(),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);
    draw_live_screen(&mut terminal, &app, &mut screen);

    let spinner_row = row_containing(&terminal, "Thinking");
    let assistant_row = row_containing(&terminal, "current response");
    assert!(spinner_row < assistant_row);
    assert!(buffer_rows(&terminal)[spinner_row as usize + 1]
        .trim()
        .is_empty());
    assert!(assistant_row < FIXED_LIVE_REGION_HEIGHT);

    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-live".to_string(),
        content: "final response".to_string(),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);
    draw_live_screen(&mut terminal, &app, &mut screen);

    assert!(terminal_text(&terminal).contains("final response"));
    assert!(!terminal_text(&terminal).contains("Thinking"));
}

#[test]
fn terminal_assistant_response_clears_generic_activity_but_keeps_active_tool_activity() {
    let mut app = App::new(None);
    app.reset_for_new_conversation();
    app.set_spinner_override(Some("Thinking".to_string()));
    app.add_user_message("terminal response".to_string());
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-terminal".to_string(),
        content: "completed response".to_string(),
        agent_id: None,
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 30)).expect("test terminal");

    terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("completed assistant should render");
    assert!(terminal_text(&terminal).contains("completed response"));
    assert!(!terminal_text(&terminal).contains("Thinking"));

    app.set_spinner_override(Some("Thinking".to_string()));
    app.add_user_message("tool follow-up".to_string());
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-active".to_string(),
        tool_name: "run_in_terminal".to_string(),
        arguments: None,
        agent_id: None,
    });
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-before-tool".to_string(),
        content: "tool follow-up response".to_string(),
        agent_id: None,
    });

    let mut tool_terminal = Terminal::new(TestBackend::new(80, 60)).expect("test terminal");
    tool_terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("active tool should render");
    assert!(terminal_text(&tool_terminal).contains("Thinking"));

    app.reset_for_new_conversation();
    app.set_spinner_override(Some("Thinking".to_string()));
    app.add_user_message("reasoning follow-up".to_string());
    app.apply(EventUpdate::ReasoningDelta {
        reasoning_id: "reasoning-active".to_string(),
        content: "working".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-before-reasoning".to_string(),
        content: "reasoning follow-up response".to_string(),
        agent_id: None,
    });

    let mut reasoning_terminal = Terminal::new(TestBackend::new(80, 60)).expect("test terminal");
    reasoning_terminal
        .draw(|frame| picopilot::tui::draw(frame, &app))
        .expect("active reasoning should render");
    assert!(terminal_text(&reasoning_terminal).contains("(thinking)"));
}

#[test]
fn assistant_markdown_visual_buffer_fixtures_at_required_widths() {
    let mut app = App::new(None);
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-markdown-fixture".to_string(),
        content: "# Ready\n\nText **bold**.\n\n```rust\nlet value = 42;\n```".to_string(),
        agent_id: None,
    });
    let changes = app.take_screen_changes();
    let entry = changes
        .iter()
        .find_map(|change| match change {
            ScreenChange::Upsert(entry) => Some(entry),
            ScreenChange::Reset | ScreenChange::Remove(_) => None,
        })
        .expect("assistant fixture screen entry");

    let expected = [
        (
            10,
            vec![
                "",
                "● Ready",
                "  ",
                "  Text ",
                "  bold.",
                "  let ",
                "  value = ",
                "  42;",
            ],
        ),
        (
            40,
            vec!["", "● Ready", "  ", "  Text bold.", "  let value = 42;"],
        ),
        (
            80,
            vec!["", "● Ready", "  ", "  Text bold.", "  let value = 42;"],
        ),
    ];
    for (width, expected) in expected {
        let actual = render_transcript_payload(entry.kind(), entry.payload(), width)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            expected.into_iter().map(str::to_string).collect::<Vec<_>>()
        );
    }
}

#[test]
fn assistant_vertical_table_rows_fit_after_the_transcript_prefix_is_added() {
    let payload = TranscriptPayload::AssistantMarkdown(
        "| A | B | C |\n| --- | --- | --- |\n| one | two | three |\n| four | five | six |"
            .to_string(),
    );
    let rendered = render_transcript_payload(LiveEntryKind::Assistant, &payload, 20);

    assert!(rendered
        .iter()
        .all(|line| UnicodeWidthStr::width(line.to_string().as_str()) <= 20));
    assert_eq!(
        rendered
            .iter()
            .filter(|line| line.to_string().contains('─'))
            .count(),
        1
    );
}

#[test]
fn app_queues_raw_assistant_markdown_for_width_aware_rendering() {
    let markdown = "| Header | Value |\n| --- | --- |\n| narrow | wide content |";
    let mut app = App::new(None);

    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-table".to_string(),
        content: markdown.to_string(),
        agent_id: None,
    });

    let entry = app
        .take_screen_changes()
        .into_iter()
        .find_map(|change| match change {
            ScreenChange::Upsert(entry) => Some(entry),
            ScreenChange::Reset | ScreenChange::Remove(_) => None,
        })
        .expect("assistant screen entry");

    assert_eq!(
        entry.payload(),
        &TranscriptPayload::AssistantMarkdown(markdown.to_string())
    );
}

#[test]
fn app_sanitizes_assistant_ansi_before_screen_storage() {
    let mut app = App::new(None);

    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-ansi".to_string(),
        content: "\u{1b}[31mred\u{1b}[0m".to_string(),
        agent_id: None,
    });

    let entry = app
        .take_screen_changes()
        .into_iter()
        .find_map(|change| match change {
            ScreenChange::Upsert(entry) => Some(entry),
            ScreenChange::Reset | ScreenChange::Remove(_) => None,
        })
        .expect("assistant screen entry");

    assert_eq!(
        entry.payload(),
        &TranscriptPayload::AssistantMarkdown("red".to_string())
    );
}

#[test]
fn production_transcript_to_buffer_preserves_prewrapped_rows_without_extra_transformation() {
    let payload = TranscriptPayload::AssistantMarkdown("alpha beta gamma".to_string());
    let expected_rows = ["          ", "● alpha   ", "  beta    ", "  gamma   "];

    let mut terminal = Terminal::with_options(TestBackend::new(10, 6), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();
    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::with_payload(
                "prewrapped-assistant",
                LiveEntryKind::Assistant,
                payload,
                false,
            )),
        )
        .expect("live transcript should be accepted");
    terminal
        .draw(|frame| {
            screen.draw_live(
                frame,
                Platform {
                    is_windows: false,
                    wt_session: false,
                },
            )
        })
        .expect("production live draw should succeed");

    let rows = terminal
        .backend()
        .buffer()
        .content()
        .chunks(10)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>();
    assert_eq!(&rows[..expected_rows.len()], expected_rows);
}

#[test]
fn wrapped_tool_result_keeps_sgr_style_on_every_fragment_without_escape_bytes() {
    let payload = TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "tool-ansi".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        content: sanitize_ansi("\u{1b}[31mred red red red red\u{1b}[0m"),
        partial_output: None,
        shell_completion: None,
        state: ToolResultState::Success,
        agent_id: None,
        cwd: std::path::PathBuf::from("."),
    });

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 16);
    let fragments = lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .filter(|span| span.content.contains("red"))
        .collect::<Vec<_>>();

    assert!(fragments.len() > 1);
    assert!(fragments
        .iter()
        .all(|span| span.style.fg == Some(ratatui::style::Color::Red)));
    assert!(lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .all(|span| !span.content.contains('\u{1b}')));
}

#[test]
fn structured_shell_output_renders_styled_terminal_text() {
    let payload = TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "shell-structured".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "printf red"})),
        content: "fallback should not render".to_string(),
        partial_output: None,
        shell_completion: Some(ShellCompletion {
            exit: Some(ShellExitMetadata {
                cwd: Some("/workspace".to_string()),
                exit_code: 0,
                output_file_path: None,
                output_preview: None,
                output_truncated: Some(false),
                shell_id: "shell-structured".to_string(),
            }),
            output: Some(sanitize_ansi("\u{1b}[31mred\u{1b}[0m")),
            image_detected: false,
        }),
        state: ToolResultState::Success,
        agent_id: None,
        cwd: std::path::PathBuf::from("/workspace"),
    });

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 40);

    assert_eq!(lines[1].to_string(), "  ⎿ \u{00a0}red");
    assert_eq!(
        lines[1]
            .spans
            .iter()
            .find(|span| span.content == "red")
            .expect("styled shell output")
            .style
            .fg,
        Some(ratatui::style::Color::Red)
    );
    assert!(!lines
        .iter()
        .any(|line| line.to_string().contains("fallback")));
}

#[test]
fn shell_completion_without_typed_output_uses_detailed_result_fallback() {
    let payload = TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "shell-detailed-fallback".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "printf output"})),
        content: "detailed fallback".to_string(),
        partial_output: None,
        shell_completion: Some(ShellCompletion {
            exit: Some(ShellExitMetadata {
                cwd: Some("/workspace".to_string()),
                exit_code: 0,
                output_file_path: None,
                output_preview: None,
                output_truncated: Some(false),
                shell_id: "shell-detailed-fallback".to_string(),
            }),
            output: None,
            image_detected: false,
        }),
        state: ToolResultState::Success,
        agent_id: None,
        cwd: std::path::PathBuf::from("/workspace"),
    });

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);

    assert!(lines
        .iter()
        .any(|line| line.to_string().ends_with("detailed fallback")));
    assert!(!lines
        .iter()
        .any(|line| line.to_string().contains("(No output)")));
}

#[test]
fn shell_completion_preserves_accumulated_partial_output_as_a_fallback() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "shell-partial-fallback".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "printf partial"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "shell-partial-fallback".to_string(),
        content: "partial output".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "shell-partial-fallback".to_string(),
        success: true,
        message: None,
        shell_completion: Some(ShellCompletion {
            exit: Some(ShellExitMetadata {
                cwd: Some("/workspace".to_string()),
                exit_code: 0,
                output_file_path: None,
                output_preview: None,
                output_truncated: None,
                shell_id: "shell-partial-fallback".to_string(),
            }),
            output: None,
            image_detected: false,
        }),
        agent_id: None,
    });

    let (content, partial_output) = app
        .entries()
        .iter()
        .find_map(|entry| match entry {
            ChatEntry::ToolResult {
                content,
                partial_output,
                ..
            } => Some((content.as_str(), partial_output.as_deref())),
            _ => None,
        })
        .expect("completed shell result");
    assert_eq!(content, "");
    assert_eq!(partial_output, Some("partial output"));
}

#[test]
fn typed_shell_output_wins_without_duplicate_fallback_sources() {
    let payload = TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "shell-output-precedence".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "printf typed"})),
        content: "detailed fallback".to_string(),
        partial_output: Some("partial fallback".to_string()),
        shell_completion: Some(ShellCompletion {
            exit: Some(ShellExitMetadata {
                cwd: Some("/workspace".to_string()),
                exit_code: 0,
                output_file_path: None,
                output_preview: Some("preview fallback".to_string()),
                output_truncated: Some(false),
                shell_id: "shell-output-precedence".to_string(),
            }),
            output: Some("typed output".to_string()),
            image_detected: false,
        }),
        state: ToolResultState::Success,
        agent_id: None,
        cwd: std::path::PathBuf::from("/workspace"),
    });

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);
    let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();

    assert_eq!(
        rendered
            .iter()
            .filter(|line| line.contains("typed output"))
            .count(),
        1
    );
    assert!(!rendered
        .iter()
        .any(|line| line.contains("preview fallback")));
    assert!(!rendered
        .iter()
        .any(|line| line.contains("detailed fallback")));
    assert!(!rendered
        .iter()
        .any(|line| line.contains("partial fallback")));
}

#[test]
fn shell_success_renders_output_empty_states_and_silent_commands() {
    let output = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("echo output", Some("output"), Some(0), Some(false), false),
        40,
    );
    assert!(output
        .iter()
        .any(|line| line.to_string().ends_with("output")));

    let empty = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("echo nothing", None, Some(0), Some(false), false),
        40,
    );
    assert!(empty
        .iter()
        .any(|line| line.to_string().ends_with("(No output)")));

    for command in [
        "mv a b",
        "cp a b",
        "rm a",
        "mkdir a",
        "rmdir a",
        "chmod 600 a",
        "chown user a",
        "chgrp group a",
        "touch a",
        "ln a b",
        "cd a",
        "export NAME=value",
        "unset NAME",
        "wait",
    ] {
        let rendered = render_transcript_payload(
            LiveEntryKind::Tool,
            &shell_result(command, None, Some(0), Some(false), false),
            40,
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.to_string().ends_with("Done")),
            "expected Done for {command}"
        );
    }
}

#[test]
fn shell_arguments_do_not_fabricate_background_completion_state() {
    let mut payload = shell_result("long-running command", None, Some(0), Some(false), false);
    if let TranscriptPayload::ToolResult(result) = &mut payload {
        result.arguments = Some(json!({
            "command": "long-running command",
            "runInBackground": true
        }));
    }

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);

    assert!(lines
        .iter()
        .any(|line| line.to_string().ends_with("(No output)")));
    assert!(!lines
        .iter()
        .any(|line| line.to_string().contains("Running in the background")));
}

#[test]
fn shell_nonzero_exit_renders_error_and_empty_command_interpretations() {
    let rendered = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("false", Some("failed"), Some(2), Some(false), false),
        40,
    );
    assert!(rendered
        .iter()
        .any(|line| line.to_string().ends_with("Error: Exit code 2")));
    assert!(rendered
        .iter()
        .any(|line| line.to_string().ends_with("failed")));
    assert!(rendered
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| {
            span.content.contains("Error: Exit code 2") && span.style.fg == Some(palette::ERROR)
        }));

    for (command, message) in [
        ("grep needle file", "No matches found"),
        ("rg needle", "No matches found"),
        ("find missing", "Some directories were inaccessible"),
        ("diff left right", "Files differ"),
        ("test -f missing", "Condition is false"),
        ("[ -f missing ]", "Condition is false"),
    ] {
        let rendered = render_transcript_payload(
            LiveEntryKind::Tool,
            &shell_result(command, None, Some(1), Some(false), false),
            40,
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.to_string().ends_with(message)),
            "expected {message} for {command}"
        );
    }
}

#[test]
fn shell_output_truncates_after_wrapping_with_nested_and_verbose_variants() {
    let five_rows = (1..=5)
        .map(|row| format!("row {row}"))
        .collect::<Vec<_>>()
        .join("\n");
    let rendered = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("printf rows", Some(&five_rows), Some(0), Some(false), false),
        40,
    );
    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("… +2 lines (ctrl+o to expand)")));
    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("row 3")));
    assert!(!rendered
        .iter()
        .any(|line| line.to_string().contains("row 4")));
    assert!(rendered
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| {
            span.content == "ctrl+o"
                && span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
        }));

    let four_rows = (1..=4)
        .map(|row| format!("row {row}"))
        .collect::<Vec<_>>()
        .join("\n");
    let four_rendered = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("printf rows", Some(&four_rows), Some(0), Some(false), false),
        40,
    );
    assert!(four_rendered
        .iter()
        .any(|line| line.to_string().contains("row 4")));
    assert!(!four_rendered
        .iter()
        .any(|line| line.to_string().contains("ctrl+o")));

    let nested = render_transcript_payload(
        LiveEntryKind::ToolNested,
        &shell_result("printf rows", Some(&five_rows), Some(0), Some(false), false),
        40,
    );
    assert!(nested
        .iter()
        .any(|line| line.to_string().contains("… +2 lines")));
    assert!(!nested
        .iter()
        .any(|line| line.to_string().contains("ctrl+o")));

    let verbose = render_transcript_payload_with_options(
        LiveEntryKind::Tool,
        &shell_result("printf rows", Some(&five_rows), Some(0), Some(false), false),
        40,
        ToolPlatform::WindowsLinux,
        0,
        true,
    );
    assert!(verbose
        .iter()
        .any(|line| line.to_string().contains("row 5")));
    assert!(!verbose
        .iter()
        .any(|line| line.to_string().contains("ctrl+o")));
}

#[test]
fn shell_wraps_at_the_independent_width_before_counting_rows() {
    let output = "1234567890 a\nb\nc\nd";
    let rendered = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("printf narrow", Some(output), Some(0), Some(false), false),
        20,
    );

    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("1234567890")));
    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("… +2 lines")));
    assert!(rendered
        .iter()
        .skip(1)
        .all(|line| line.to_string().trim_start().len() <= 25));
}

#[test]
fn shell_output_preserves_styles_and_interior_blank_lines_without_trailing_space() {
    let output = "\n\u{1b}[31mred red red\u{1b}[0m  \n\nsecond   \n";
    let rendered = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("printf styled", Some(output), Some(0), Some(false), false),
        40,
    );
    let text = rendered.iter().map(ToString::to_string).collect::<Vec<_>>();

    assert_eq!(text[1], "  ⎿ \u{00a0}red red red");
    assert_eq!(text[2], "     ");
    assert_eq!(text[3], "     second");
    assert!(rendered
        .iter()
        .flat_map(|line| line.spans.iter())
        .filter(|span| span.content.contains("red"))
        .all(|span| span.style.fg == Some(ratatui::style::Color::Red)));
    assert!(text
        .iter()
        .all(|line| !line.ends_with(' ') || line == "     "));
}

#[test]
fn bash_progress_keeps_timing_and_the_last_five_output_lines_live() {
    let no_output = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "progress-empty".to_string(),
        tool_name: "bash".to_string(),
        output: String::new(),
        status: String::new(),
        kind: ToolProgressKind::Tool,
        agent_id: None,
        started_at: Some(0),
        timeout: Some("2m".to_string()),
    });
    let empty_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &no_output,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );
    assert!(empty_lines
        .iter()
        .any(|line| line.to_string().contains("Running…")));
    assert!(empty_lines
        .iter()
        .any(|line| line.to_string().contains("timeout 2m")));
    assert!(empty_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| {
            span.content.contains("Running…")
                && span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::DIM)
        }));

    let output = (1..=6)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let with_output = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "progress-output".to_string(),
        tool_name: "bash".to_string(),
        output: sanitize_ansi(&output),
        status: String::new(),
        kind: ToolProgressKind::Tool,
        agent_id: None,
        started_at: None,
        timeout: Some("2m".to_string()),
    });
    let output_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &with_output,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );
    assert!(!output_lines
        .iter()
        .any(|line| line.to_string().contains("line 1")));
    assert!(output_lines
        .iter()
        .any(|line| line.to_string().contains("line 2")));
    assert!(output_lines
        .iter()
        .any(|line| line.to_string().contains("line 6")));
    assert!(output_lines
        .iter()
        .any(|line| line.to_string().contains("+1 lines")));
}

#[test]
fn bash_progress_elapsed_time_uses_the_sampled_frame_clock() {
    let payload = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "progress-clock".to_string(),
        tool_name: "bash".to_string(),
        output: String::new(),
        status: String::new(),
        kind: ToolProgressKind::Tool,
        agent_id: None,
        started_at: Some(1_000),
        timeout: None,
    });

    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &payload,
        80,
        ToolPlatform::WindowsLinux,
        12_000,
    );

    assert!(lines.iter().any(|line| line.to_string().contains("11s")));
}

#[test]
fn bash_progress_formats_numeric_timeout_values_for_display() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "progress-timeout".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({
            "command": "long-running command",
            "timeoutMs": 65_000
        })),
        agent_id: None,
    });

    let timeout = app
        .entries()
        .iter()
        .find_map(|entry| match entry {
            ChatEntry::ToolProgress { timeout, .. } => timeout.as_deref(),
            _ => None,
        })
        .expect("timeout should be stored on the live progress entry");

    assert_eq!(timeout, "1m 5s");
}

#[test]
fn bash_progress_hides_zero_line_delta_and_unqualified_byte_count() {
    let payload = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "progress-short-output".to_string(),
        tool_name: "bash".to_string(),
        output: "line".to_string(),
        status: String::new(),
        kind: ToolProgressKind::Tool,
        agent_id: None,
        started_at: None,
        timeout: None,
    });

    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &payload,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert!(!lines
        .iter()
        .any(|line| line.to_string().contains("+0 lines")));
    assert!(!lines.iter().any(|line| line.to_string().contains("bytes")));
}

#[test]
fn shell_json_lines_pretty_print_only_when_the_value_round_trips() {
    let rendered = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result(
            "printf json",
            Some(r#"{"name":"picopilot","items":[1,2]}"#),
            Some(0),
            Some(false),
            false,
        ),
        80,
    );
    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("\"name\": \"picopilot\"")));
    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("\"items\": [")));
}

#[test]
fn shell_image_and_sdk_truncation_metadata_render_truthfully() {
    let image = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("image command", None, Some(0), Some(false), true),
        80,
    );
    assert!(image.iter().any(|line| line
        .to_string()
        .contains("[Image data detected and sent to Claude]")));
    assert!(!image
        .iter()
        .any(|line| line.to_string().contains("base64-secret")));

    let truncated = render_transcript_payload(
        LiveEntryKind::Tool,
        &shell_result("large command", Some("preview"), Some(0), Some(true), false),
        80,
    );
    assert!(truncated
        .iter()
        .any(|line| line.to_string().contains("output truncated")));
    assert!(!truncated
        .iter()
        .any(|line| line.to_string().contains("+0 lines")));
}

#[test]
fn tool_error_normalization_preserves_sgr_styles_without_escape_bytes() {
    let payload = TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "tool-error-ansi".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        content: sanitize_ansi("<error>failure \u{1b}[31mred\u{1b}[0m</error>"),
        partial_output: None,
        shell_completion: None,
        state: ToolResultState::Error,
        agent_id: None,
        cwd: std::path::PathBuf::from("."),
    });

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);
    let red = lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|span| span.content.contains("red"))
        .expect("styled error content");

    assert_eq!(red.style.fg, Some(ratatui::style::Color::Red));
    assert!(lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .all(|span| !span.content.contains('\u{1b}')));
    assert!(lines
        .iter()
        .any(|line| line.to_string().contains("Error: failure red")));
}

#[test]
fn app_keeps_incremental_ansi_state_per_logical_stream() {
    let mut app = App::new(None);

    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-red".to_string(),
        content: "\u{1b}[31".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-green".to_string(),
        content: "\u{1b}[32".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-red".to_string(),
        content: "mred".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-green".to_string(),
        content: "mgreen".to_string(),
        agent_id: None,
    });

    let assistants = app
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::Assistant {
                message_id,
                content,
                ..
            } => Some((message_id.as_str(), content.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        assistants,
        vec![("assistant-red", "red"), ("assistant-green", "green"),]
    );
}

#[test]
fn reset_drops_unfinished_tool_ansi_state_before_a_reused_id() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-reused".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "echo test"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-reused".to_string(),
        content: "before \u{1b}[31".to_string(),
        agent_id: None,
    });

    app.reset_for_new_conversation();
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-reused".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "echo test"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-reused".to_string(),
        content: "mcontinued".to_string(),
        agent_id: None,
    });

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        ChatEntry::ToolProgress { output, .. } if output == "mcontinued"
    )));
}

#[test]
fn idle_and_reconnect_drop_unfinished_ansi_state() {
    let mut app = App::new(None);
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-lifecycle".to_string(),
        content: "\u{1b}[31".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::Idle);
    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-lifecycle".to_string(),
        content: "mcontinued".to_string(),
        agent_id: None,
    });

    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-lifecycle".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-lifecycle".to_string(),
        content: "tool \u{1b}[31".to_string(),
        agent_id: None,
    });
    app.set_reconnecting(true);
    app.set_reconnecting(false);
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-lifecycle".to_string(),
        content: "mcontinued".to_string(),
        agent_id: None,
    });

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        ChatEntry::Assistant { content, .. } if content == "mcontinued"
    )));
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        ChatEntry::ToolProgress { output, .. } if output == "tool mcontinued"
    )));
}

#[test]
fn all_untrusted_display_surfaces_are_plain_or_sanitized_before_storage() {
    let mut app = App::new(None);
    app.add_user_message("user \u{1b}[31mtext".to_string());
    app.apply(EventUpdate::Reasoning {
        reasoning_id: "reasoning-1".to_string(),
        content: "reasoning \u{1b}[2Jtext".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::Banner {
        severity: picopilot::events::BannerSeverity::Warning,
        message: "banner \u{1b}]0;title\u{07}text".to_string(),
        url: Some("https://example.test/\u{1b}[31murl".to_string()),
    });
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-display".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "printf '\u{1b}[31marg"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-display".to_string(),
        success: false,
        message: Some("<error>failure \u{1b}[31mtext</error>".to_string()),
        shell_completion: None,
        agent_id: None,
    });

    assert!(app.entries().iter().all(|entry| match entry {
        ChatEntry::User(content)
        | ChatEntry::Diagnostic(content)
        | ChatEntry::Reasoning { content, .. } => !content.contains('\u{1b}'),
        ChatEntry::Banner { message, url, .. } => {
            !message.contains('\u{1b}') && url.as_deref().is_none_or(|url| !url.contains('\u{1b}'))
        }
        ChatEntry::ToolResult { .. } => true,
        _ => true,
    }));

    let result = app
        .entries()
        .iter()
        .find_map(|entry| match entry {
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
            _ => None,
        })
        .expect("tool result should be stored");
    let rendered = render_transcript_payload(LiveEntryKind::Tool, &result, 80);
    assert!(rendered
        .iter()
        .any(|line| line.to_string().contains("Error: failure text")));
}

#[test]
fn test_backend_never_receives_untrusted_escape_or_control_characters() {
    let mut app = App::new(None);
    app.add_user_message("user \u{1b}[2J\u{0007}text".to_string());
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-controls".to_string(),
        content: "assistant \u{1b}]0;title\u{0007}text".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::Reasoning {
        reasoning_id: "reasoning-controls".to_string(),
        content: "reasoning \u{009b}2Jtext".to_string(),
        agent_id: Some("agent \u{1b}[31m".to_string()),
    });
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-controls".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": "printf '\u{1b}[31marg"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-controls".to_string(),
        content: "output \u{1b}[31mred\u{1b}[0m\u{0008}".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-controls".to_string(),
        success: false,
        message: Some("<error>failure \u{1b}[31mred</error>".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    app.apply(EventUpdate::Banner {
        severity: picopilot::events::BannerSeverity::Warning,
        message: "banner \u{1b}7text".to_string(),
        url: None,
    });
    app.apply(EventUpdate::SubagentStarted {
        name: "worker".to_string(),
        description: "worker task".to_string(),
        display_name: "worker".to_string(),
        tool_call_id: "subagent-controls".to_string(),
        agent_id: Some("agent \u{1b}[31m".to_string()),
    });
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-argument-controls".to_string(),
        tool_name: "custom \u{1b}[31m".to_string(),
        arguments: Some(json!({"key \u{1b}[31m": "value \u{1b}[2J"})),
        agent_id: None,
    });

    let mut terminal = Terminal::new(TestBackend::new(100, 80)).expect("test terminal");
    let mut screen = ScreenModel::default();
    for change in app.take_screen_changes() {
        screen
            .apply_change(&mut terminal, change)
            .expect("screen change should apply");
    }
    terminal
        .draw(|frame| screen.draw_live(frame, Platform::default()))
        .expect("live screen should render");

    assert!(terminal.backend().buffer().content().iter().all(|cell| {
        cell.symbol().chars().all(|character| {
            !character.is_control() && !(('\u{0080}'..='\u{009f}').contains(&character))
        })
    }));
}

#[test]
fn tool_progress_starts_fresh_after_partial_tool_output() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-progress-isolation".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-progress-isolation".to_string(),
        content: "prefix \u{1b}[3".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-progress-isolation".to_string(),
        content: "complete".to_string(),
        agent_id: None,
    });

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        ChatEntry::ToolProgress { status, .. } if status == "complete"
    )));
}

#[test]
fn tool_output_and_progress_keep_separate_live_values() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-output-status".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-status".to_string(),
        content: "first".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-output-status".to_string(),
        content: "waiting".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-status".to_string(),
        content: "second".to_string(),
        agent_id: None,
    });

    let (output, status) = app
        .entries()
        .iter()
        .find_map(|entry| match entry {
            ChatEntry::ToolProgress { output, status, .. } => {
                Some((output.as_str(), status.as_str()))
            }
            _ => None,
        })
        .expect("live tool progress entry");
    assert_eq!(output, "firstsecond");
    assert_eq!(status, "waiting");
}

#[test]
fn tool_progress_tab_uses_its_own_columns() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-progress-tab".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-progress-tab".to_string(),
        content: "1234567".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-progress-tab".to_string(),
        content: "\tcomplete".to_string(),
        agent_id: None,
    });

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        ChatEntry::ToolProgress { status, .. } if status == "        complete"
    )));
}

#[test]
fn concurrent_tool_output_streams_remain_independent() {
    let mut app = App::new(None);
    for tool_call_id in ["tool-output-red", "tool-output-green"] {
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: tool_call_id.to_string(),
            tool_name: "bash".to_string(),
            arguments: None,
            agent_id: None,
        });
    }
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-red".to_string(),
        content: "red \u{1b}[31".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-green".to_string(),
        content: "green \u{1b}[32".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-red".to_string(),
        content: "mR".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-green".to_string(),
        content: "mG".to_string(),
        agent_id: None,
    });

    let progress = app
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::ToolProgress {
                tool_call_id,
                output,
                ..
            } => Some((tool_call_id.as_str(), output.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(progress.contains(&("tool-output-red", "red \u{1b}[31mR")));
    assert!(progress.contains(&("tool-output-green", "green \u{1b}[32mG")));
}

#[test]
fn progress_does_not_corrupt_a_later_output_continuation() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-output-continuation".to_string(),
        tool_name: "bash".to_string(),
        arguments: None,
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-continuation".to_string(),
        content: "prefix \u{1b}[31".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-output-continuation".to_string(),
        content: "complete".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-output-continuation".to_string(),
        content: "mred".to_string(),
        agent_id: None,
    });

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        ChatEntry::ToolProgress { output, status, .. }
            if output == "prefix \u{1b}[31mred" && status == "complete"
    )));
}

#[test]
fn non_assistant_entries_keep_the_pre_rendered_payload_path() {
    let mut app = App::new(None);
    app.add_user_message("pre-rendered user".to_string());

    let entry = app
        .take_screen_changes()
        .into_iter()
        .find_map(|change| match change {
            ScreenChange::Upsert(entry) => Some(entry),
            ScreenChange::Reset | ScreenChange::Remove(_) => None,
        })
        .expect("user screen entry");

    assert!(matches!(
        entry.payload(),
        TranscriptPayload::PreRendered(lines) if lines.iter().any(|line| line.to_string() == "pre-rendered user")
    ));
}

#[test]
fn live_assistant_tables_rerender_after_a_width_change() {
    let content =
        "| Name | Description |\n| --- | --- |\n| alpha | a long description that needs room |";
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::with_payload(
                "assistant-table",
                LiveEntryKind::Assistant,
                TranscriptPayload::AssistantMarkdown(content.to_string()),
                false,
            )),
        )
        .expect("live table should apply");

    let narrow = screen
        .live_lines_at_width(
            Platform {
                is_windows: false,
                wt_session: false,
            },
            24,
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let wide = screen
        .live_lines_at_width(
            Platform {
                is_windows: false,
                wt_session: false,
            },
            80,
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    assert_ne!(narrow, wide);
    assert!(matches!(
        screen.live_entries()[0].payload(),
        TranscriptPayload::AssistantMarkdown(value) if value == content
    ));
}

#[test]
fn completed_assistant_tables_commit_at_the_current_width_and_keep_canonical_payload() {
    let content = "| Header | Value |\n| --- | --- |\n| key | a value that wraps |";
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(40, 24), terminal_options())
        .expect("inline terminal should initialize");
    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::with_payload(
                "assistant-table",
                LiveEntryKind::Assistant,
                TranscriptPayload::AssistantMarkdown(content.to_string()),
                false,
            )),
        )
        .expect("live table should apply");
    let live_rows = screen
        .live_lines_at_width(
            Platform {
                is_windows: false,
                wt_session: false,
            },
            40,
        )
        .len();

    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::with_payload(
                "assistant-table",
                LiveEntryKind::Assistant,
                TranscriptPayload::AssistantMarkdown(content.to_string()),
                true,
            )),
        )
        .expect("completed table should commit");

    assert_eq!(screen.committed_entries()[0].height() as usize, live_rows);
    assert_eq!(screen.committed_count(), 1);
    assert!(matches!(
        screen.committed_entries()[0].payload(),
        TranscriptPayload::AssistantMarkdown(value) if value == content
    ));
}

#[test]
fn notice_severity_uses_shared_warning_and_error_palette_tiers() {
    let warning = render_transcript_payload(
        LiveEntryKind::Other,
        &TranscriptPayload::Notice {
            kind: picopilot::screen_model::NoticeKind::Warning,
            content: "warning text".to_string(),
        },
        80,
    );
    let recoverable = render_transcript_payload(
        LiveEntryKind::Other,
        &TranscriptPayload::Notice {
            kind: picopilot::screen_model::NoticeKind::Warning,
            content: "recoverable text".to_string(),
        },
        80,
    );
    let blocking = render_transcript_payload(
        LiveEntryKind::Other,
        &TranscriptPayload::Notice {
            kind: picopilot::screen_model::NoticeKind::Error,
            content: "blocking text".to_string(),
        },
        80,
    );

    assert_eq!(warning[1].spans[0].style.fg, Some(palette::WARNING));
    assert_eq!(recoverable[1].spans[0].style.fg, Some(palette::WARNING));
    assert_eq!(blocking[1].spans[0].style.fg, Some(palette::ERROR));
    assert!(!warning[1].to_string().contains("warning:"));
    assert!(!recoverable[1].to_string().contains("retry:"));
    assert!(!blocking[1].to_string().contains("error:"));
}

#[test]
fn completed_history_is_not_recommitted_or_rerendered_by_later_updates() {
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(40, 24), terminal_options())
        .expect("inline terminal should initialize");
    let entry = ScreenEntry::with_payload(
        "assistant-table",
        LiveEntryKind::Assistant,
        TranscriptPayload::AssistantMarkdown("| H | V |\n| --- | --- |\n| a | b |".to_string()),
        true,
    );
    screen
        .apply_change(&mut terminal, ScreenChange::Upsert(entry))
        .expect("completed table should commit");
    let committed_height = screen.committed_entries()[0].height();

    terminal
        .resize(ratatui::layout::Rect::new(0, 0, 80, 24))
        .expect("terminal should resize");
    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::with_payload(
                "assistant-table",
                LiveEntryKind::Assistant,
                TranscriptPayload::AssistantMarkdown("late update".to_string()),
                true,
            )),
        )
        .expect("late update should be ignored");

    assert_eq!(screen.committed_count(), 1);
    assert_eq!(screen.committed_entries()[0].height(), committed_height);
}

#[test]
fn committed_entry_updates_are_ignored_without_inserting_a_duplicate() {
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let collapsed = ScreenEntry::with_payload(
        "reasoning-1",
        LiveEntryKind::Other,
        TranscriptPayload::PreRendered(vec![Line::from("✻ Thinking…")]),
        true,
    );
    screen
        .apply_change(&mut terminal, ScreenChange::Upsert(collapsed))
        .expect("collapsed entry should commit");

    let late_update = ScreenEntry::with_payload(
        "reasoning-1",
        LiveEntryKind::Other,
        TranscriptPayload::PreRendered(vec![Line::from("  full reasoning")]),
        true,
    );
    screen
        .apply_change(&mut terminal, ScreenChange::Upsert(late_update))
        .expect("late committed update should be ignored");

    assert_eq!(screen.committed_count(), 1);
    assert_eq!(screen.committed_entries()[0].id(), "reasoning-1");
    assert!(matches!(
        screen.committed_entries()[0].payload(),
        TranscriptPayload::PreRendered(lines) if lines == &[Line::from("✻ Thinking…")]
    ));
}

#[test]
fn verbose_mode_invalidates_cached_tool_result_rendering() {
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let content = (1..=11)
        .map(|line| format!("error line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::with_payload(
                "tool-result",
                LiveEntryKind::Tool,
                TranscriptPayload::ToolResult(test_tool_result(
                    "custom_tool",
                    &content,
                    ToolResultState::Error,
                    None,
                )),
                false,
            )),
        )
        .expect("tool result should be live");

    let collapsed = screen
        .live_lines_at_width(Platform::default(), 80)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(collapsed
        .iter()
        .any(|line| line.contains("ctrl+o to see all")));

    screen.set_verbose(true);
    let expanded = screen
        .live_lines_at_width(Platform::default(), 80)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(expanded.iter().any(|line| line.contains("error line 11")));
    assert!(!expanded
        .iter()
        .any(|line| line.contains("ctrl+o to see all")));
}

fn updated_entry_id(change: &ScreenChange) -> Option<picopilot::screen_model::TranscriptEntryId> {
    match change {
        ScreenChange::Upsert(entry) => Some(entry.id().to_string()),
        ScreenChange::Reset | ScreenChange::Remove(_) => None,
    }
}

#[test]
fn main_screen_setup_does_not_enter_the_alternate_screen() {
    let mut output = Vec::new();

    enter_main_screen(&mut output).expect("main-screen setup should succeed");

    assert_eq!(output, b"\x1b[?2004h");
    assert!(!output.windows(8).any(|window| window == b"\x1b[?1049h"));
}

#[test]
fn inline_viewport_uses_the_measured_fixed_live_region() {
    assert_eq!(FIXED_LIVE_REGION_HEIGHT, 22);
    assert_eq!(
        terminal_options().viewport,
        Viewport::Inline(FIXED_LIVE_REGION_HEIGHT)
    );

    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    assert_eq!(terminal.get_frame().area().height, FIXED_LIVE_REGION_HEIGHT);
}

#[test]
fn completing_a_live_entry_inserts_its_exact_lines_before_the_viewport() {
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();
    screen
        .start_live(
            "message-1",
            LiveEntryKind::Assistant,
            vec![Line::from("first line"), Line::from("second line")],
        )
        .expect("live entry should start");

    screen
        .commit_live(&mut terminal, "message-1")
        .expect("live entry should commit");
    terminal
        .draw(|frame| screen.draw_live(frame, Platform::default()))
        .expect("live viewport should redraw");

    let buffer = terminal.backend().buffer();
    let rows = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert!(rows.iter().any(|row| row.contains("first line")));
    assert!(rows.iter().any(|row| row.contains("second line")));
    assert_eq!(screen.committed_count(), 1);
    assert!(screen.is_committed("message-1"));
}

#[test]
fn committed_entries_cannot_be_mutated_by_late_updates() {
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();
    screen
        .start_live(
            "message-1",
            LiveEntryKind::Assistant,
            vec![Line::from("original")],
        )
        .expect("live entry should start");
    screen
        .commit_live(&mut terminal, "message-1")
        .expect("live entry should commit");

    assert!(!screen.update_live("message-1", vec![Line::from("late correction")]));
    assert_eq!(screen.committed_count(), 1);
    assert!(screen.is_committed("message-1"));
    assert!(screen
        .start_live(
            "message-1",
            LiveEntryKind::Assistant,
            vec![Line::from("late correction")],
        )
        .is_err());
}

#[test]
fn live_entries_can_update_until_completion() {
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();
    screen
        .start_live("bash-1", LiveEntryKind::Bash, vec![Line::from("running")])
        .expect("live entry should start");

    assert!(screen.update_live("bash-1", vec![Line::from("progress 1")]));
    assert_eq!(
        screen.live_entries()[0].lines(),
        &[Line::from("progress 1")]
    );

    screen
        .commit_live(&mut terminal, "bash-1")
        .expect("live entry should commit");
    assert!(!screen.update_live("bash-1", vec![Line::from("progress 2")]));
}

#[test]
fn explicit_commit_cannot_bypass_the_front_of_the_queue() {
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();
    screen
        .start_live("front", LiveEntryKind::Assistant, vec![Line::from("front")])
        .expect("front entry should start");
    screen
        .start_live("behind", LiveEntryKind::Other, vec![Line::from("behind")])
        .expect("behind entry should start");

    assert!(!screen
        .commit_live(&mut terminal, "behind")
        .expect("out-of-order commit should be rejected"));
    assert_eq!(screen.live_entries().len(), 2);
}

#[test]
fn live_lines_are_limited_to_the_available_viewport_rows() {
    let mut screen = ScreenModel::default();
    screen
        .start_live(
            "bash-1",
            LiveEntryKind::Bash,
            vec![
                Line::from("header"),
                Line::from("progress"),
                Line::from("status"),
            ],
        )
        .expect("live entry should start");

    assert_eq!(
        screen.visible_live_lines(Platform::default(), 2),
        vec![Line::from("header"), Line::from("progress")]
    );
}

#[test]
fn new_conversation_resets_screen_identity_and_commits_reused_entries() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 30), terminal_options())
        .expect("inline terminal should initialize");

    app.add_user_message("conversation A".to_string());
    app.apply(EventUpdate::AssistantMessage {
        message_id: "reused-message-id".to_string(),
        content: "response A".to_string(),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);
    assert_eq!(screen.committed_count(), 2);

    app.reset_for_new_conversation();
    app.add_user_message("conversation B".to_string());
    app.apply(EventUpdate::AssistantMessage {
        message_id: "reused-message-id".to_string(),
        content: "response B".to_string(),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    assert_eq!(screen.committed_count(), 2);
    assert!(terminal_text(&terminal).contains("conversation B"));
    assert!(terminal_text(&terminal).contains("response B"));
}

#[test]
fn resuming_a_session_resets_screen_metadata_and_renders_history() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");

    app.add_user_message("before resume".to_string());
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    app.replace_history(&[github_copilot_sdk::types::SessionEvent {
        id: "event-user".to_string(),
        timestamp: "2026-09-05T12:00:00Z".to_string(),
        parent_id: None,
        ephemeral: None,
        agent_id: None,
        debug_cli_received_at_ms: None,
        debug_ws_forwarded_at_ms: None,
        event_type: "user.message".to_string(),
        data: json!({ "content": "resumed history", "source": "user" }),
    }]);
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    assert_eq!(screen.committed_count(), 1);
    assert!(terminal_text(&terminal).contains("resumed history"));
}

#[test]
fn same_display_name_subagents_keep_separate_screen_entries() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(100, 30), terminal_options())
        .expect("inline terminal should initialize");

    for agent_id in ["agent-1", "agent-2"] {
        app.apply(EventUpdate::SubagentStarted {
            name: "worker".to_string(),
            tool_call_id: format!("tool-{agent_id}"),
            description: format!("task for {agent_id}"),
            display_name: "Worker".to_string(),
            agent_id: Some(agent_id.to_string()),
        });
    }
    for agent_id in ["agent-1", "agent-2"] {
        app.apply(EventUpdate::SubagentCompleted {
            name: "worker".to_string(),
            tool_call_id: format!("tool-{agent_id}"),
            cancelled: false,
            duration_ms: None,
            total_tool_calls: None,
            total_tokens: None,
            agent_id: Some(agent_id.to_string()),
        });
    }
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    assert_eq!(screen.committed_count(), 2);
    assert!(
        terminal_text(&terminal)
            .matches("Task(task for agent-")
            .count()
            >= 2
    );
}

#[test]
fn entry_ids_are_stable_for_updates_and_fresh_after_transition() {
    let mut app = App::new(None);
    app.add_user_message("first".to_string());
    let first_id = app
        .take_screen_changes()
        .iter()
        .find_map(updated_entry_id)
        .expect("user entry should have an ID");

    app.apply(EventUpdate::UserMessage {
        content: "first canonical".to_string(),
    });
    let updated_id = app
        .take_screen_changes()
        .iter()
        .find_map(updated_entry_id)
        .expect("updated user entry should have an ID");
    assert_eq!(first_id, updated_id);

    app.reset_for_new_conversation();
    app.add_user_message("second conversation".to_string());
    let second_id = app
        .take_screen_changes()
        .iter()
        .find_map(updated_entry_id)
        .expect("new user entry should have an ID");
    assert_ne!(first_id, second_id);
}

#[test]
fn updating_one_entry_emits_one_incremental_screen_change() {
    let mut app = App::new(None);
    app.add_user_message("first".to_string());
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-1".to_string(),
        content: "response".to_string(),
        agent_id: None,
    });
    let _ = app.take_screen_changes();

    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-1".to_string(),
        content: "corrected response".to_string(),
        agent_id: None,
    });
    let changes = app.take_screen_changes();

    assert_eq!(changes.len(), 1);
    assert!(matches!(changes[0], ScreenChange::Upsert(_)));
}

#[test]
fn later_completed_entries_wait_for_earlier_live_entries() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(100, 24), terminal_options())
        .expect("inline terminal should initialize");

    app.apply(EventUpdate::AssistantDelta {
        message_id: "assistant-1".to_string(),
        content: "assistant live".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-1".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({ "command": "echo done" })),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-1".to_string(),
        success: true,
        message: Some("tool completed".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);
    assert_eq!(screen.committed_count(), 0);

    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-1".to_string(),
        content: "assistant final".to_string(),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    let rendered = terminal_text(&terminal);
    assert_eq!(screen.committed_count(), 3);
    assert!(rendered.find("assistant final") < rendered.find("tool completed"));
}

#[test]
fn tool_result_stays_after_messages_received_between_start_and_completion() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(100, 30), terminal_options())
        .expect("inline terminal should initialize");

    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-1".to_string(),
        tool_name: "edit".to_string(),
        arguments: Some(json!({"file_path": "src/main.rs", "old_string": "a"})),
        agent_id: None,
    });
    app.apply(EventUpdate::AssistantMessage {
        message_id: "assistant-1".to_string(),
        content: "I will inspect the result next.".to_string(),
        agent_id: None,
    });

    let header = app
        .entries()
        .iter()
        .find(|entry| matches!(entry, ChatEntry::Tool { .. }))
        .expect("tool header should be retained");
    assert!(matches!(
        header,
        ChatEntry::Tool {
            tool_call_id,
            arguments: Some(arguments),
            ..
        } if tool_call_id == "tool-1" && arguments["file_path"] == "src/main.rs"
    ));

    apply_pending_changes(&mut app, &mut screen, &mut terminal);
    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-1".to_string(),
        success: true,
        message: Some("updated".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    let rendered = terminal_text(&terminal);
    let header_position = rendered.find("Edit(src/main.rs)").expect("tool header");
    let assistant_position = rendered
        .find("I will inspect the result next.")
        .expect("interleaved assistant message");
    let result_position = rendered.find("updated").expect("tool result");
    assert!(header_position < assistant_position);
    assert!(assistant_position < result_position);
}

#[test]
fn overlapping_tools_keep_reverse_completion_order() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(100, 30), terminal_options())
        .expect("inline terminal should initialize");

    for tool_call_id in ["tool-a", "tool-b"] {
        app.apply(EventUpdate::ToolStarted {
            tool_call_id: tool_call_id.to_string(),
            tool_name: "bash".to_string(),
            arguments: Some(json!({"command": format!("echo {tool_call_id}")})),
            agent_id: None,
        });
    }
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-b".to_string(),
        success: true,
        message: Some("result b".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);
    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-a".to_string(),
        success: true,
        message: Some("result a".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    let rendered = terminal_text(&terminal);
    let header_a = rendered.find("Bash(echo tool-a)").expect("tool a header");
    let header_b = rendered.find("Bash(echo tool-b)").expect("tool b header");
    let result_b = rendered.find("result b").expect("tool b result");
    let result_a = rendered.find("result a").expect("tool a result");
    assert!(header_a < header_b);
    assert!(header_b < result_b);
    assert!(result_b < result_a);
}

#[test]
fn tool_progress_is_call_scoped_and_late_completion_is_ignored() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-a".to_string(),
        tool_name: "grep".to_string(),
        arguments: Some(json!({"pattern": "alpha"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-b".to_string(),
        tool_name: "glob".to_string(),
        arguments: Some(json!({"pattern": "*.rs"})),
        agent_id: None,
    });

    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-a".to_string(),
        content: "a output".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-b".to_string(),
        content: "b progress".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-a".to_string(),
        content: "a status".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-a".to_string(),
        content: " tail".to_string(),
        agent_id: None,
    });

    let progress = app
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::ToolProgress {
                tool_call_id,
                output,
                status,
                ..
            } => Some((tool_call_id.as_str(), output.as_str(), status.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        progress,
        vec![
            ("tool-a", "a output tail", "a status"),
            ("tool-b", "", "b progress"),
        ]
    );

    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-a".to_string(),
        success: true,
        message: Some("first result".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    app.apply(EventUpdate::ToolOutput {
        tool_call_id: "tool-a".to_string(),
        content: "late output".to_string(),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-a".to_string(),
        success: true,
        message: Some("duplicate result".to_string()),
        shell_completion: None,
        agent_id: None,
    });

    let results = app
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::ToolResult {
                tool_call_id,
                content,
                ..
            } => Some((tool_call_id.as_str(), content.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results, vec![("tool-a", "first result")]);
    assert!(!app.entries().iter().any(|entry| {
        matches!(
            entry,
            ChatEntry::ToolProgress { tool_call_id, output, .. }
                if tool_call_id == "tool-a" && output.contains("late output")
        )
    }));
}

#[test]
fn tool_header_and_progress_ids_stay_stable_until_result_is_created() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-1".to_string(),
        tool_name: "read".to_string(),
        arguments: Some(json!({"file_path": "README.md"})),
        agent_id: None,
    });

    let start_changes = app.take_screen_changes();
    let header_id = match &start_changes[0] {
        ScreenChange::Upsert(entry) => entry.id().to_string(),
        _ => panic!("tool start should create a header update"),
    };
    let progress_id = match &start_changes[1] {
        ScreenChange::Upsert(entry) => entry.id().to_string(),
        _ => panic!("tool start should create a progress update"),
    };

    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-1".to_string(),
        content: "reading".to_string(),
        agent_id: None,
    });
    let progress_update = app.take_screen_changes();
    assert!(matches!(
        progress_update.as_slice(),
        [ScreenChange::Upsert(entry)] if entry.id() == progress_id
    ));

    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-1".to_string(),
        success: true,
        message: Some("read it".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    let completion_changes = app.take_screen_changes();
    assert!(matches!(
        completion_changes.as_slice(),
        [
            ScreenChange::Upsert(header),
            ScreenChange::Remove(progress),
            ScreenChange::Upsert(result),
        ] if header.id() == header_id
            && progress == &progress_id
            && result.id() != header_id
            && result.id() != progress_id
    ));
}

#[test]
fn conversation_reset_clears_unresolved_tool_presentation_state() {
    let mut app = App::new(None);
    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-1".to_string(),
        tool_name: "glob".to_string(),
        arguments: Some(json!({"pattern": "*.rs"})),
        agent_id: None,
    });
    let _ = app.take_screen_changes();

    app.reset_for_new_conversation();
    assert!(app.entries().is_empty());
    assert!(matches!(
        app.take_screen_changes().as_slice(),
        [ScreenChange::Reset]
    ));

    app.apply(EventUpdate::ToolCompleted {
        tool_call_id: "tool-1".to_string(),
        success: true,
        message: Some("late result".to_string()),
        shell_completion: None,
        agent_id: None,
    });
    assert!(app.take_screen_changes().is_empty());
}

fn test_tool_header(
    tool_name: &str,
    arguments: serde_json::Value,
    state: ToolCallState,
    agent_id: Option<&str>,
) -> ToolHeaderPayload {
    ToolHeaderPayload {
        tool_call_id: "tool-test".to_string(),
        tool_name: tool_name.to_string(),
        arguments: Some(arguments),
        agent_id: agent_id.map(ToString::to_string),
        started_at: 0,
        state,
        cwd: std::path::PathBuf::from("/workspace"),
    }
}

fn test_tool_result(
    tool_name: &str,
    content: &str,
    state: ToolResultState,
    agent_id: Option<&str>,
) -> ToolResultPayload {
    ToolResultPayload {
        tool_call_id: "tool-test".to_string(),
        tool_name: tool_name.to_string(),
        arguments: None,
        content: content.to_string(),
        partial_output: None,
        shell_completion: None,
        state,
        agent_id: agent_id.map(ToString::to_string),
        cwd: std::path::PathBuf::from("/workspace"),
    }
}

fn file_edit_result(
    tool_name: &str,
    arguments: serde_json::Value,
    content: &str,
) -> TranscriptPayload {
    TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "file-edit-test".to_string(),
        tool_name: tool_name.to_string(),
        arguments: Some(arguments),
        content: content.to_string(),
        partial_output: None,
        shell_completion: None,
        state: ToolResultState::Success,
        agent_id: None,
        cwd: std::path::PathBuf::from("/workspace"),
    })
}

fn shell_result(
    command: &str,
    output: Option<&str>,
    exit_code: Option<i64>,
    output_truncated: Option<bool>,
    image_detected: bool,
) -> TranscriptPayload {
    let output = output.map(sanitize_ansi);
    TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "shell-test".to_string(),
        tool_name: "bash".to_string(),
        arguments: Some(json!({"command": command})),
        content: output.clone().unwrap_or_default(),
        partial_output: None,
        shell_completion: Some(ShellCompletion {
            exit: exit_code.map(|exit_code| ShellExitMetadata {
                cwd: Some("/workspace".to_string()),
                exit_code,
                output_file_path: None,
                output_preview: None,
                output_truncated,
                shell_id: "shell-test".to_string(),
            }),
            output,
            image_detected,
        }),
        state: if exit_code.is_some_and(|exit_code| exit_code != 0) {
            ToolResultState::Error
        } else {
            ToolResultState::Success
        },
        agent_id: None,
        cwd: std::path::PathBuf::from("/workspace"),
    })
}

#[test]
fn tool_headers_use_platform_glyphs_states_and_a_shared_blink_phase() {
    let queued = TranscriptPayload::ToolHeader(test_tool_header(
        "read",
        json!({"file_path": "README.md"}),
        ToolCallState::Queued,
        None,
    ));
    let running = TranscriptPayload::ToolHeader(test_tool_header(
        "read",
        json!({"file_path": "README.md"}),
        ToolCallState::Running,
        None,
    ));
    let success = TranscriptPayload::ToolHeader(test_tool_header(
        "read",
        json!({"file_path": "README.md"}),
        ToolCallState::Success,
        None,
    ));
    let error = TranscriptPayload::ToolHeader(test_tool_header(
        "read",
        json!({"file_path": "README.md"}),
        ToolCallState::Error,
        None,
    ));

    let queued_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &queued,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );
    assert_eq!(queued_lines[1].to_string(), "● Read(README.md)");

    let running_visible = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &running,
        80,
        ToolPlatform::WindowsLinux,
        599,
    );
    let running_hidden = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &running,
        80,
        ToolPlatform::WindowsLinux,
        600,
    );
    assert_eq!(running_visible[1].to_string(), "● Read(README.md)");
    assert_eq!(running_hidden[1].to_string(), "  Read(README.md)");

    let mac = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &running,
        80,
        ToolPlatform::MacOs,
        0,
    );
    assert_eq!(mac[1].to_string(), "⏺ Read(README.md)");

    let success_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &success,
        80,
        ToolPlatform::WindowsLinux,
        600,
    );
    let error_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &error,
        80,
        ToolPlatform::WindowsLinux,
        600,
    );
    assert_eq!(success_lines[1].to_string(), "● Read(README.md)");
    assert_eq!(error_lines[1].to_string(), "● Read(README.md)");
    assert_eq!(success_lines[1].spans[0].style.fg, Some(palette::SUCCESS));
    assert_eq!(error_lines[1].spans[0].style.fg, Some(palette::ERROR));

    let second_running = TranscriptPayload::ToolHeader(test_tool_header(
        "glob",
        json!({"pattern": "*.rs"}),
        ToolCallState::Running,
        None,
    ));
    let first_phase = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &running,
        80,
        ToolPlatform::WindowsLinux,
        600,
    );
    let second_phase = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &second_running,
        80,
        ToolPlatform::WindowsLinux,
        600,
    );
    assert_eq!(first_phase[1].to_string().chars().next(), Some(' '));
    assert_eq!(second_phase[1].to_string().chars().next(), Some(' '));
}

#[test]
fn tool_headers_omit_empty_parentheses_and_nested_spacing() {
    let empty_summary = TranscriptPayload::ToolHeader(test_tool_header(
        "custom_tool",
        json!(null),
        ToolCallState::Running,
        None,
    ));
    let nested = TranscriptPayload::ToolHeader(test_tool_header(
        "read",
        json!({"file_path": "README.md"}),
        ToolCallState::Running,
        Some("agent-1"),
    ));
    let hidden_name = TranscriptPayload::ToolHeader(test_tool_header(
        "",
        json!({"value": "ignored"}),
        ToolCallState::Running,
        None,
    ));

    let empty_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &empty_summary,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );
    let nested_lines = render_transcript_payload_with_clock(
        LiveEntryKind::ToolNested,
        &nested,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );
    let hidden_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &hidden_name,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(empty_lines[1].to_string(), "● Custom Tool");
    assert_eq!(nested_lines.len(), 1);
    assert_eq!(nested_lines[0].to_string(), "● Read(README.md)");
    assert!(hidden_lines.is_empty());
}

#[test]
fn top_level_tool_progress_follows_its_header_without_a_separator() {
    let mut app = App::new(None);
    let mut screen = ScreenModel::default();
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");

    app.apply(EventUpdate::ToolStarted {
        tool_call_id: "tool-progress".to_string(),
        tool_name: "read".to_string(),
        arguments: Some(json!({"file_path": "README.md"})),
        agent_id: None,
    });
    app.apply(EventUpdate::ToolProgress {
        tool_call_id: "tool-progress".to_string(),
        content: "reading".to_string(),
        agent_id: None,
    });
    apply_pending_changes(&mut app, &mut screen, &mut terminal);

    let lines = screen
        .live_lines_at_width(
            Platform {
                is_windows: false,
                wt_session: false,
            },
            80,
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    assert_eq!(
        lines,
        vec![
            "".to_string(),
            "● Read(README.md)".to_string(),
            "  ⎿ \u{00a0}reading".to_string(),
        ]
    );
}

#[test]
fn model_only_tool_progress_states_have_deterministic_single_rows() {
    let permission = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "permission-1".to_string(),
        tool_name: "read".to_string(),
        output: String::new(),
        status: String::new(),
        kind: ToolProgressKind::Permission,
        agent_id: None,
        started_at: None,
        timeout: None,
    });
    let classifier = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "classifier-1".to_string(),
        tool_name: "read".to_string(),
        output: String::new(),
        status: String::new(),
        kind: ToolProgressKind::Classifier,
        agent_id: None,
        started_at: None,
        timeout: None,
    });
    let nested_classifier = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "classifier-2".to_string(),
        tool_name: "read".to_string(),
        output: String::new(),
        status: "classifying".to_string(),
        kind: ToolProgressKind::Classifier,
        agent_id: Some("agent-1".to_string()),
        started_at: None,
        timeout: None,
    });

    let permission_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &permission,
        40,
        ToolPlatform::WindowsLinux,
        0,
    );
    let classifier_lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &classifier,
        40,
        ToolPlatform::WindowsLinux,
        0,
    );
    let nested_classifier_lines = render_transcript_payload_with_clock(
        LiveEntryKind::ToolNested,
        &nested_classifier,
        40,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(
        permission_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["  ⎿ \u{00a0}Waiting for permission…".to_string()]
    );
    assert!(classifier_lines.is_empty());
    assert_eq!(nested_classifier_lines.len(), 1);
    assert_eq!(nested_classifier_lines[0].to_string(), "classifying");
}

#[test]
fn tool_progress_is_one_clipped_row_even_with_long_multiline_content() {
    let payload = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "progress-1".to_string(),
        tool_name: "read".to_string(),
        output: String::new(),
        status: "0123456789abcdef\nsecond line".to_string(),
        kind: ToolProgressKind::Tool,
        agent_id: None,
        started_at: None,
        timeout: None,
    });

    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &payload,
        12,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(lines.len(), 1);
    assert!(lines[0].width() <= 12);
    assert!(!lines[0].to_string().contains('\n'));
    assert!(lines[0].to_string().starts_with("  ⎿ \u{00a0}"));
}

#[test]
fn nested_tool_progress_is_one_clipped_row_without_a_gutter() {
    let payload = TranscriptPayload::ToolProgress(ToolProgressPayload {
        tool_call_id: "progress-nested".to_string(),
        tool_name: "read".to_string(),
        output: String::new(),
        status: "0123456789abcdef\nsecond line".to_string(),
        kind: ToolProgressKind::Tool,
        agent_id: Some("agent-1".to_string()),
        started_at: None,
        timeout: None,
    });

    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::ToolNested,
        &payload,
        12,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(lines.len(), 1);
    assert!(lines[0].width() <= 12);
    assert!(!lines[0].to_string().contains('\n'));
    assert!(!lines[0].to_string().contains('⎿'));
}

#[test]
fn two_line_bash_summaries_use_two_physical_header_rows() {
    let payload = TranscriptPayload::ToolHeader(test_tool_header(
        "bash",
        json!({"command": "echo first\necho second"}),
        ToolCallState::Running,
        None,
    ));

    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &payload,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );
    let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();

    assert_eq!(rendered.len(), 3);
    assert_eq!(rendered[1], "● Bash(echo first");
    assert_eq!(rendered[2], "  echo second)");
    assert!(rendered.iter().all(|line| !line.contains('\n')));
}

#[test]
fn narrow_two_line_bash_summaries_clip_each_row_without_breaking_parentheses() {
    let payload = TranscriptPayload::ToolHeader(test_tool_header(
        "bash",
        json!({"command": "echo first command\necho second command"}),
        ToolCallState::Running,
        None,
    ));

    for width in [10, 12, 20] {
        let lines = render_transcript_payload_with_clock(
            LiveEntryKind::Tool,
            &payload,
            width,
            ToolPlatform::WindowsLinux,
            0,
        );
        let first = lines[1].to_string();
        let second = lines[2].to_string();

        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.width() <= width));
        assert!(lines.iter().all(|line| !line.to_string().contains('\n')));
        assert!(first.starts_with("● Bash("));
        assert!(second.starts_with("  "));
        assert_eq!(
            first.chars().filter(|character| *character == '(').count(),
            1
        );
        assert_eq!(
            second.chars().filter(|character| *character == ')').count(),
            1
        );
        assert!(second.ends_with(')'));
    }
}

#[test]
fn tool_surfaces_fit_the_required_focus_widths() {
    let header = TranscriptPayload::ToolHeader(test_tool_header(
        "read",
        json!({"file_path": "/workspace/a/very/long/path/to/a/file.rs"}),
        ToolCallState::Running,
        None,
    ));
    let result = TranscriptPayload::ToolResult(test_tool_result(
        "read",
        "first line with enough text to wrap\nsecond line\nthird line",
        ToolResultState::Success,
        None,
    ));

    for width in [10, 40, 80] {
        for payload in [&header, &result] {
            let lines = render_transcript_payload_with_clock(
                LiveEntryKind::Tool,
                payload,
                width,
                ToolPlatform::WindowsLinux,
                0,
            );
            assert!(lines.iter().all(|line| line.width() <= width));
        }
    }
}

#[test]
fn tool_header_truncates_without_wrapping_at_narrow_widths() {
    let payload = TranscriptPayload::ToolHeader(test_tool_header(
        "bash",
        json!({"command": "echo a very long command that does not fit"}),
        ToolCallState::Running,
        None,
    ));
    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &payload,
        10,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(lines.len(), 2);
    assert!(lines[1].width() <= 10);
    assert!(!lines[1].to_string().contains('\n'));
}

#[test]
fn tool_result_uses_the_five_cell_gutter_and_nested_results_do_not_stack_it() {
    let result = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        "first\n\nthird",
        ToolResultState::Success,
        None,
    ));
    let nested = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        "nested result",
        ToolResultState::Success,
        Some("agent-1"),
    ));
    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &result,
        40,
        ToolPlatform::WindowsLinux,
        0,
    );
    let nested_lines = render_transcript_payload_with_clock(
        LiveEntryKind::ToolNested,
        &nested,
        40,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(lines[1].to_string(), "  ⎿ \u{00a0}first");
    assert_eq!(lines[2].to_string(), "     ");
    assert_eq!(lines[3].to_string(), "     third");
    assert!(!lines[2].to_string().contains('⎿'));
    assert_eq!(nested_lines.len(), 1);
    assert_eq!(nested_lines[0].to_string(), "nested result");
}

#[test]
fn successful_edit_result_renders_a_semantic_diff_instead_of_generic_text() {
    let payload = TranscriptPayload::ToolResult(ToolResultPayload {
        tool_call_id: "edit-diff".to_string(),
        tool_name: "edit".to_string(),
        arguments: Some(json!({
            "file_path": "src/main.rs",
            "old_string": "old",
            "new_string": "new"
        })),
        content: "updated".to_string(),
        partial_output: None,
        shell_completion: None,
        state: ToolResultState::Success,
        agent_id: None,
        cwd: std::path::PathBuf::from("/workspace"),
    });

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);
    let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();

    assert_eq!(rendered[1], "  ⎿ \u{00a0}Added 1 line, removed 1 line");
    assert!(rendered[2].trim_end().ends_with("      1 -old"));
    assert!(rendered[3].trim_end().ends_with("      1 +new"));
    assert!(lines[2]
        .spans
        .iter()
        .any(|span| span.style.bg == Some(palette::DIFF_REMOVED)));
    assert!(lines[3]
        .spans
        .iter()
        .any(|span| span.style.bg == Some(palette::DIFF_ADDED)));
    assert!(!rendered.iter().any(|line| line.contains("updated")));

    let count_span = lines[1]
        .spans
        .iter()
        .find(|span| span.content == "1")
        .expect("summary count");
    assert!(count_span
        .style
        .add_modifier
        .contains(ratatui::style::Modifier::BOLD));
}

#[test]
fn file_edit_summary_uses_the_required_grammar_for_additions_removals_and_mixes() {
    let cases = [
        (
            json!({
                "file_path": "src/main.rs",
                "old_string": "",
                "new_string": "new\n"
            }),
            "  ⎿ \u{00a0}Added 1 line",
            1,
        ),
        (
            json!({
                "file_path": "src/main.rs",
                "old_string": "old\n",
                "new_string": ""
            }),
            "  ⎿ \u{00a0}Removed 1 line",
            1,
        ),
        (
            json!({
                "file_path": "src/main.rs",
                "old_string": "old\n",
                "new_string": "new\n"
            }),
            "  ⎿ \u{00a0}Added 1 line, removed 1 line",
            2,
        ),
    ];

    for (arguments, expected_summary, expected_bold_counts) in cases {
        let payload = file_edit_result("edit", arguments, "completion text");
        let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);

        assert_eq!(lines[1].to_string(), expected_summary);
        assert_eq!(
            lines[1]
                .spans
                .iter()
                .filter(|span| span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD))
                .count(),
            expected_bold_counts
        );
    }
}

#[test]
fn create_and_write_results_diff_from_empty_content() {
    let create = file_edit_result(
        "create",
        json!({"file_path": "src/new.rs", "content": "first\nsecond\n"}),
        "created",
    );
    let create_lines = render_transcript_payload(LiveEntryKind::Tool, &create, 80);
    let create_text = create_lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert_eq!(create_text[1], "  ⎿ \u{00a0}Added 2 lines");
    assert!(create_text.iter().any(|line| line.contains("+first")));
    assert!(create_text.iter().any(|line| line.contains("+second")));

    let write_empty = file_edit_result(
        "write",
        json!({"file_path": "src/empty.txt", "content": ""}),
        "written",
    );
    let write_lines = render_transcript_payload(LiveEntryKind::Tool, &write_empty, 80);
    assert_eq!(write_lines[1].to_string(), "  ⎿ \u{00a0}Added 0 lines");
    assert_eq!(write_lines.len(), 2);
}

#[test]
fn file_edit_diffs_have_no_write_result_row_cap() {
    let content = (1..=12)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let payload = file_edit_result(
        "write",
        json!({"file_path": "src/output.txt", "content": content}),
        "ignored",
    );
    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);

    assert_eq!(
        lines
            .iter()
            .filter(|line| line.to_string().contains('+'))
            .count(),
        12
    );
    assert!(!lines.iter().any(|line| line.to_string().contains("ctrl+o")));
}

#[test]
fn edit_argument_aliases_are_semantic_and_missing_inputs_keep_generic_results() {
    let aliases = file_edit_result(
        "edit",
        json!({
            "filePath": "src/main.rs",
            "oldString": "before",
            "newString": "after"
        }),
        "completion text",
    );
    let alias_lines = render_transcript_payload(LiveEntryKind::Tool, &aliases, 80);
    assert_eq!(
        alias_lines[1].to_string(),
        "  ⎿ \u{00a0}Added 1 line, removed 1 line"
    );

    let missing_new = file_edit_result(
        "edit",
        json!({"file_path": "src/main.rs", "old_string": "before"}),
        "completion text",
    );
    let missing_lines = render_transcript_payload(LiveEntryKind::Tool, &missing_new, 80);
    assert!(missing_lines
        .iter()
        .any(|line| line.to_string().contains("completion text")));
    assert!(!missing_lines
        .iter()
        .any(|line| line.to_string().contains("Added")));
}

#[test]
fn oversized_edits_do_not_claim_every_source_line_changed() {
    let unchanged = "same\n".repeat(110_000);
    let old = format!("{unchanged}old\n");
    let new = format!("{unchanged}new\n");
    let payload = file_edit_result(
        "edit",
        json!({
            "file_path": "src/large.rs",
            "old_string": old,
            "new_string": new
        }),
        "updated",
    );

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);
    let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();

    assert!(rendered.iter().any(|line| line.contains("updated")));
    assert!(!rendered.iter().any(|line| line.contains("Added")));
    assert!(!rendered.iter().any(|line| line.contains("Removed")));
}

#[test]
fn valid_mutation_headers_use_update_and_create_source_names() {
    let update = TranscriptPayload::ToolHeader(test_tool_header(
        "edit",
        json!({
            "filePath": "src/main.rs",
            "old_string": "before",
            "new_string": "after"
        }),
        ToolCallState::Success,
        None,
    ));
    let create = TranscriptPayload::ToolHeader(test_tool_header(
        "create",
        json!({"file_path": "src/new.rs", "content": "new"}),
        ToolCallState::Success,
        None,
    ));
    let write = TranscriptPayload::ToolHeader(test_tool_header(
        "write",
        json!({"file_path": "src/out.txt", "content": "new"}),
        ToolCallState::Success,
        None,
    ));
    let incomplete_write = TranscriptPayload::ToolHeader(test_tool_header(
        "write",
        json!({"file_path": "src/incomplete.txt"}),
        ToolCallState::Success,
        None,
    ));

    for (payload, expected) in [
        (update, "● Update(src/main.rs)"),
        (create, "● Create(src/new.rs)"),
        (write, "● Create(src/out.txt)"),
        (incomplete_write, "● Write(src/incomplete.txt)"),
    ] {
        let lines = render_transcript_payload_with_clock(
            LiveEntryKind::Tool,
            &payload,
            80,
            ToolPlatform::WindowsLinux,
            0,
        );
        assert_eq!(lines[1].to_string(), expected);
    }
}

#[test]
fn file_edit_hunks_keep_three_context_lines_and_separate_distant_changes() {
    let old = (1..=15)
        .map(|line| match line {
            4 => "old one".to_string(),
            12 => "old two".to_string(),
            line => format!("line {line}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let new = (1..=15)
        .map(|line| match line {
            4 => "new one".to_string(),
            12 => "new two".to_string(),
            line => format!("line {line}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let payload = file_edit_result(
        "edit",
        json!({"file_path": "src/main.rs", "old_string": old, "new_string": new}),
        "ignored",
    );
    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);
    let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();

    for context in ["line 1", "line 2", "line 3", "line 5", "line 6", "line 7"] {
        assert!(rendered.iter().any(|line| line.contains(context)));
    }
    assert!(!rendered.iter().any(|line| line.contains("line 8")));
    assert_eq!(
        rendered.iter().filter(|line| line.trim() == "...").count(),
        1
    );
    let separator = rendered
        .iter()
        .position(|line| line.trim() == "...")
        .expect("distant hunk separator");
    assert!(!rendered[separator + 1].trim().is_empty());
    assert!(lines[separator].spans.iter().any(|span| span
        .style
        .add_modifier
        .contains(ratatui::style::Modifier::DIM)));
}

#[test]
fn file_edit_rows_wrap_with_repeated_sigils_and_full_changed_backgrounds() {
    let payload = file_edit_result(
        "edit",
        json!({
            "file_path": "src/main.rs",
            "old_string": "old line abcdefghijklmnop",
            "new_string": "new line qrstuvwxyzabcdef"
        }),
        "ignored",
    );
    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 32);
    let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();
    let removed = rendered
        .iter()
        .filter(|line| line.contains('-'))
        .collect::<Vec<_>>();
    let added = rendered
        .iter()
        .filter(|line| line.contains('+'))
        .collect::<Vec<_>>();

    assert!(removed.len() > 1);
    assert!(added.len() > 1);
    assert!(removed[0].contains(" 1 -"));
    assert!(added[0].contains(" 1 +"));
    assert!(removed[1].contains('-'));
    assert!(added[1].contains('+'));
    assert!(!removed[1].contains(" 1 -"));
    assert!(!added[1].contains(" 1 +"));
    let removed_start = rendered
        .iter()
        .position(|line| line.contains(" 1 -"))
        .expect("removed row");
    let added_start = rendered
        .iter()
        .position(|line| line.contains(" 1 +"))
        .expect("added row");
    assert_eq!(
        lines[removed_start].width(),
        lines[removed_start + 1].width()
    );
    assert_eq!(lines[added_start].width(), lines[added_start + 1].width());
    assert!(lines.iter().all(|line| line.width() <= 32));
}

#[test]
fn file_edit_diff_renders_at_narrow_width() {
    let payload = file_edit_result(
        "edit",
        json!({
            "file_path": "src/main.rs",
            "old_string": "old",
            "new_string": "new"
        }),
        "ignored",
    );

    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 12);

    assert!(lines.iter().any(|line| line.to_string().contains("-")));
    assert!(lines.iter().any(|line| line.to_string().contains("+")));
}

#[test]
fn file_edit_word_highlighting_obeys_the_change_ratio_boundary() {
    let below = file_edit_result(
        "edit",
        json!({
            "file_path": "src/main.rs",
            "old_string": "keep same old value",
            "new_string": "keep same new value"
        }),
        "ignored",
    );
    let below_lines = render_transcript_payload(LiveEntryKind::Tool, &below, 80);
    assert!(below_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| { span.style.bg == Some(palette::DIFF_ADDED_WORD) }));
    assert!(below_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| { span.style.bg == Some(palette::DIFF_REMOVED_WORD) }));

    let above = file_edit_result(
        "edit",
        json!({
            "file_path": "src/main.rs",
            "old_string": "one two",
            "new_string": "three four"
        }),
        "ignored",
    );
    let above_lines = render_transcript_payload(LiveEntryKind::Tool, &above, 80);
    assert!(!above_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| {
            span.style.bg == Some(palette::DIFF_ADDED_WORD)
                || span.style.bg == Some(palette::DIFF_REMOVED_WORD)
        }));
}

#[test]
fn file_edit_context_body_is_unstyled_while_its_gutters_are_dim() {
    let payload = file_edit_result(
        "edit",
        json!({
            "file_path": "src/main.rs",
            "old_string": "same\nold",
            "new_string": "same\nnew"
        }),
        "ignored",
    );
    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 80);
    let context = lines
        .iter()
        .find(|line| line.to_string().contains("same"))
        .expect("context row");
    let body = context
        .spans
        .iter()
        .find(|span| span.content.contains("same"))
        .expect("context body");
    let diff_gutter = context
        .spans
        .iter()
        .find(|span| span.content == " 1  ")
        .expect("context diff gutter");

    assert_eq!(body.style.bg, None);
    assert_eq!(body.style.fg, Some(palette::TEXT));
    assert!(!body
        .style
        .add_modifier
        .contains(ratatui::style::Modifier::DIM));
    assert!(diff_gutter
        .style
        .add_modifier
        .contains(ratatui::style::Modifier::DIM));
}

#[test]
fn file_edit_unicode_content_keeps_graphemes_intact_when_wrapping() {
    let payload = file_edit_result(
        "edit",
        json!({
            "file_path": "src/main.rs",
            "old_string": "keep cafe 👩‍💻 alpha",
            "new_string": "keep café 👩‍💻 omega"
        }),
        "ignored",
    );
    let lines = render_transcript_payload(LiveEntryKind::Tool, &payload, 28);

    assert!(lines.iter().any(|line| line.to_string().contains("👩‍💻")));
    assert!(lines.iter().all(|line| line.width() <= 28));
}

#[test]
fn tool_cancellation_is_a_single_dim_message() {
    let payload = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        "ignored",
        ToolResultState::Cancelled,
        None,
    ));
    let lines = render_transcript_payload_with_clock(
        LiveEntryKind::Tool,
        &payload,
        80,
        ToolPlatform::WindowsLinux,
        0,
    );

    assert_eq!(
        lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
        vec![
            "".to_string(),
            "  ⎿ \u{00a0}Interrupted · What should Claude do instead?".to_string(),
        ]
    );
    assert!(lines[1].spans[0].style.add_modifier == ratatui::style::Modifier::DIM);
}

#[test]
fn tool_errors_normalize_wrappers_and_input_validation() {
    let input_validation = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        "<tool_use_error>InputValidationError: missing path</tool_use_error>",
        ToolResultState::Error,
        None,
    ));
    let existing_prefix = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        "<error>Error: already normalized</error>",
        ToolResultState::Error,
        None,
    ));
    let ordinary = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        "<error>something failed</error>",
        ToolResultState::Error,
        None,
    ));

    let render = |payload: &TranscriptPayload| {
        render_transcript_payload_with_options(
            LiveEntryKind::Tool,
            payload,
            80,
            ToolPlatform::WindowsLinux,
            0,
            false,
        )
    };

    assert!(render(&input_validation)
        .iter()
        .any(|line| line.to_string().contains("Invalid tool parameters")));
    assert!(render(&existing_prefix)
        .iter()
        .any(|line| line.to_string().contains("Error: already normalized")));
    assert!(render(&ordinary)
        .iter()
        .any(|line| line.to_string().contains("Error: something failed")));
}

#[test]
fn tool_errors_and_write_results_use_their_ten_line_markers() {
    let eleven_lines = (1..=11)
        .map(|line| format!("error line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let error = TranscriptPayload::ToolResult(test_tool_result(
        "custom_tool",
        &eleven_lines,
        ToolResultState::Error,
        None,
    ));
    let twelve_lines = (1..=12)
        .map(|line| format!("content line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let write = TranscriptPayload::ToolResult(test_tool_result(
        "write",
        &twelve_lines,
        ToolResultState::Success,
        None,
    ));

    let render = |payload: &TranscriptPayload, verbose| {
        render_transcript_payload_with_options(
            LiveEntryKind::Tool,
            payload,
            80,
            ToolPlatform::WindowsLinux,
            0,
            verbose,
        )
    };
    let error_lines = render(&error, false);
    let verbose_error_lines = render(&error, true);
    let write_lines = render(&write, false);

    assert!(error_lines
        .iter()
        .any(|line| line.to_string().contains("… +1 line (ctrl+o to see all)")));
    assert!(error_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .any(|span| span.content == "ctrl+o"
            && span
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)));
    assert!(!verbose_error_lines
        .iter()
        .any(|line| line.to_string().contains("ctrl+o to see all")));
    assert!(verbose_error_lines
        .iter()
        .any(|line| line.to_string().contains("error line 11")));
    assert!(write_lines
        .iter()
        .any(|line| line.to_string().contains("… +2 lines (ctrl+o to expand)")));
}

#[test]
fn removing_front_live_entry_commits_completed_entries_behind_it() {
    let mut terminal = Terminal::with_options(TestBackend::new(80, 24), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();

    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::new(
                "live-front",
                LiveEntryKind::Assistant,
                vec![Line::from("still running")],
                false,
            )),
        )
        .expect("live entry should apply");
    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Upsert(ScreenEntry::new(
                "completed-behind",
                LiveEntryKind::Other,
                vec![Line::from("completed")],
                true,
            )),
        )
        .expect("completed entry should apply");

    assert_eq!(screen.committed_count(), 0);

    screen
        .apply_change(
            &mut terminal,
            ScreenChange::Remove("live-front".to_string()),
        )
        .expect("front entry should be removed");

    assert_eq!(screen.committed_count(), 1);
    assert!(screen.is_committed("completed-behind"));
    assert!(terminal_text(&terminal).contains("completed"));
}

#[test]
fn committed_long_lines_need_wrapped_height_before_insert() {
    let mut terminal = Terminal::with_options(TestBackend::new(10, 30), terminal_options())
        .expect("inline terminal should initialize");
    let mut screen = ScreenModel::default();
    screen
        .start_live(
            "long-line",
            LiveEntryKind::Assistant,
            vec![Line::from("0123456789ABCDEFGHIJ")],
        )
        .expect("live entry should start");

    screen
        .commit_live(&mut terminal, "long-line")
        .expect("live entry should commit");
    terminal
        .draw(|frame| screen.draw_live(frame, Platform::default()))
        .expect("live viewport should redraw");

    assert_eq!(screen.committed_entries()[0].height() as usize, 4);
    assert!(terminal_text(&terminal).contains("012345"));
    assert!(terminal_text(&terminal).contains("01234567"));
    assert!(terminal_text(&terminal).contains("89ABCDEF"));
    assert!(terminal_text(&terminal).contains("GHIJ"));
}

#[test]
fn transcript_visual_buffers_hold_surface_shapes_at_focus_widths() {
    let body = vec![Line::from("alpha beta gamma")];
    let user_fill = Style::default().bg(Color::Rgb(55, 55, 55));
    let assistant_dot = if cfg!(target_os = "macos") {
        "⏺ "
    } else {
        "● "
    };

    for width in [1, 2, 10, 40, 80] {
        let user_lines = render_entry_lines(LiveEntryKind::User, &body, width);
        let assistant_lines = render_entry_lines(LiveEntryKind::Assistant, &body, width);

        assert!(!user_lines.is_empty());
        assert!(!assistant_lines.is_empty());
        assert_eq!(user_lines[0], Line::default());
        assert_eq!(assistant_lines[0], Line::default());
        if width >= 3 {
            assert_eq!(user_lines[1].width(), width);
            assert!(user_lines[1].to_string().starts_with("❯ "));
            assert!(assistant_lines[1].to_string().starts_with(assistant_dot));
            assert!(user_lines[1]
                .spans
                .iter()
                .any(|span| span.style == user_fill));
        } else {
            assert!(user_lines[1].width() >= width);
            assert!(assistant_lines[1].width() >= width);
        }

        let mut terminal =
            Terminal::new(TestBackend::new(width as u16, 20)).expect("test terminal");
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(user_lines.clone()), frame.area());
                frame.render_widget(Paragraph::new(assistant_lines.clone()), frame.area());
            })
            .expect("surface should render at the focused width");
    }
}

#[test]
fn assistant_body_uses_the_full_width_after_its_two_cell_gutter() {
    let lines = render_entry_lines(LiveEntryKind::Assistant, &[Line::from("12345678")], 10);
    let expected_prefix = if cfg!(target_os = "macos") {
        "⏺ "
    } else {
        "● "
    };

    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1].to_string(), format!("{expected_prefix}12345678"));
    assert_eq!(lines[1].width(), 10);
}

#[test]
fn transcript_width_arithmetic_is_explicit_at_ten_and_eighty_columns() {
    for width in [10, 80] {
        let body = vec![Line::from("x".repeat(width * 2))];
        let user_lines = render_entry_lines(LiveEntryKind::User, &body, width);
        let assistant_lines = render_entry_lines(LiveEntryKind::Assistant, &body, width);

        assert_eq!(user_lines[0], Line::default());
        assert_eq!(user_lines[1].width(), width);
        assert_eq!(
            user_lines[1]
                .to_string()
                .chars()
                .filter(|character| *character == 'x')
                .count(),
            width - 3
        );
        assert_eq!(
            user_lines[2]
                .to_string()
                .chars()
                .filter(|character| *character == 'x')
                .count(),
            width - 1
        );
        assert!(user_lines[1]
            .spans
            .iter()
            .any(|span| span.style.bg == Some(palette::USER_MESSAGE_BACKGROUND)));
        assert_eq!(user_lines[0].style, Style::default());

        assert_eq!(assistant_lines[1].width(), width);
        assert_eq!(assistant_lines[2].width(), width);
        assert_eq!(
            assistant_lines[1]
                .to_string()
                .chars()
                .filter(|character| *character == 'x')
                .count(),
            width - 2
        );
        assert_eq!(
            assistant_lines[2]
                .to_string()
                .chars()
                .filter(|character| *character == 'x')
                .count(),
            width - 2
        );

        let mut terminal = Terminal::new(TestBackend::new(width as u16, 4))
            .expect("test terminal should initialize");
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(user_lines.clone()), frame.area());
            })
            .expect("prewrapped user lines should render");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .take(width * user_lines.len())
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains(&user_lines[1].to_string()));
        assert!(rendered.contains(&user_lines[2].to_string()));
    }
}

#[test]
fn prewrapped_messages_keep_their_surface_shape_across_required_widths() {
    for width in [1, 2, 10, 40, 80] {
        let short_user = render_entry_lines(LiveEntryKind::User, &[Line::from("short")], width);
        let wrapped_user = render_entry_lines(
            LiveEntryKind::User,
            &[Line::from("alpha beta gamma")],
            width,
        );
        let hard_newline_user = render_entry_lines(
            LiveEntryKind::User,
            &[Line::from("first"), Line::from("second")],
            width,
        );
        let assistant = render_entry_lines(
            LiveEntryKind::Assistant,
            &[Line::from("alpha beta gamma")],
            width,
        );

        assert!(!short_user.is_empty());
        assert!(!wrapped_user.is_empty());
        assert!(!hard_newline_user.is_empty());
        assert!(!assistant.is_empty());
        assert_eq!(short_user[0], Line::default());
        assert_eq!(hard_newline_user[0], Line::default());
        let hard_newline_text = hard_newline_user
            .iter()
            .skip(1)
            .map(ToString::to_string)
            .collect::<String>();
        assert!(hard_newline_text.contains('s'));
        if width >= 10 {
            assert!(hard_newline_user
                .iter()
                .skip(1)
                .any(|line| line.to_string().contains("second")));
        }
        assert!(assistant
            .iter()
            .skip(2)
            .all(|line| line.to_string().starts_with("  ")));

        let mut terminal = Terminal::new(TestBackend::new(width as u16, 20))
            .expect("test terminal should initialize");
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(short_user.clone()), frame.area());
                frame.render_widget(Paragraph::new(assistant.clone()), frame.area());
            })
            .expect("prewrapped rows should render at every required width");
    }
}

#[test]
fn consecutive_message_surfaces_have_one_separator_each() {
    let user = render_entry_lines(LiveEntryKind::User, &[Line::from("one")], 10);
    let second_user = render_entry_lines(LiveEntryKind::User, &[Line::from("two")], 10);
    let assistant = render_entry_lines(LiveEntryKind::Assistant, &[Line::from("one")], 10);
    let second_assistant = render_entry_lines(LiveEntryKind::Assistant, &[Line::from("two")], 10);

    let mut users = user.clone();
    users.extend(second_user);
    assert_eq!(
        users
            .iter()
            .filter(|line| line.to_string().is_empty())
            .count(),
        2
    );

    let mut assistants = assistant.clone();
    assistants.extend(second_assistant);
    assert_eq!(
        assistants
            .iter()
            .filter(|line| line.to_string().is_empty())
            .count(),
        2
    );

    let mut mixed = user;
    mixed.extend(render_entry_lines(
        LiveEntryKind::Assistant,
        &[Line::from("response")],
        10,
    ));
    assert_eq!(
        mixed
            .iter()
            .filter(|line| line.to_string().is_empty())
            .count(),
        2
    );
}

#[test]
fn nested_assistant_content_has_no_glyph_or_top_level_separator() {
    let lines = render_entry_lines(
        LiveEntryKind::AssistantNested,
        &[Line::from("nested output")],
        40,
    );

    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].to_string(), "nested output");
}

#[test]
fn wide_graphemes_are_retained_when_the_body_capacity_is_smaller() {
    for kind in [LiveEntryKind::User, LiveEntryKind::Assistant] {
        let lines = render_entry_lines(kind, &[Line::from("界")], 2);
        assert!(lines.iter().any(|line| line.to_string().contains('界')));
    }
}

#[test]
fn transcript_wrapping_covers_required_widths_and_unicode_clusters() {
    let body = vec![
        Line::from("first line"),
        Line::default(),
        Line::from("界 e\u{301} 👩‍💻\t wider-than-width"),
    ];

    for width in [1, 2, 3, 20, 40, 80, 120] {
        for kind in [LiveEntryKind::User, LiveEntryKind::Assistant] {
            let lines = render_entry_lines(kind, &body, width);
            let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();
            let flattened = rendered.join("");

            assert!(flattened.contains('f'));
            assert!(flattened.contains('界'));
            assert!(flattened.contains("é"));
            assert!(flattened.contains("👩‍💻"));
            assert!(rendered.iter().all(|line| !line.contains('\t')));
            assert!(rendered.iter().any(|line| line.trim().is_empty()));
        }
    }
}

#[test]
fn commit_height_matches_the_rendered_vector_at_required_widths() {
    let payload = TranscriptPayload::AssistantMarkdown(
        "first line\n\n界 e\u{301} 👩‍💻\t wider-than-width".to_string(),
    );

    for width in [1, 2, 3, 20, 40, 80, 120] {
        let expected = render_transcript_payload(LiveEntryKind::Assistant, &payload, width);
        let mut screen = ScreenModel::default();
        let mut terminal = Terminal::with_options(
            TestBackend::new(width as u16, FIXED_LIVE_REGION_HEIGHT),
            terminal_options(),
        )
        .expect("inline terminal should initialize");

        screen
            .apply_change(
                &mut terminal,
                ScreenChange::Upsert(ScreenEntry::with_payload(
                    format!("assistant-{width}"),
                    LiveEntryKind::Assistant,
                    payload.clone(),
                    true,
                )),
            )
            .expect("completed entry should commit");

        assert_eq!(
            screen.committed_entries()[0].height() as usize,
            expected.len(),
            "committed height mismatch at width {width}"
        );
    }
}

#[test]
fn committed_and_live_rendering_have_identical_rows_for_one_entry() {
    let width = 40;
    let body = vec![Line::from("alpha beta gamma")];
    let expected = render_entry_lines(LiveEntryKind::Assistant, &body, width);
    let mut screen = ScreenModel::default();
    let mut terminal =
        Terminal::with_options(TestBackend::new(width as u16, 24), terminal_options())
            .expect("inline terminal should initialize");

    screen
        .start_live("assistant-1", LiveEntryKind::Assistant, body)
        .expect("live entry should start");
    assert_eq!(
        screen.live_lines_at_width(
            Platform {
                is_windows: false,
                wt_session: false,
            },
            width,
        ),
        expected
    );

    screen
        .commit_live(&mut terminal, "assistant-1")
        .expect("live entry should commit");
    assert_eq!(
        screen.committed_entries()[0].height() as usize,
        expected.len()
    );
    let rendered = terminal_text(&terminal);
    for line in expected.iter().filter(|line| !line.to_string().is_empty()) {
        assert!(rendered.contains(line.to_string().trim_end()));
    }
}

#[test]
fn assistant_streaming_preview_is_disabled_on_windows_or_windows_terminal() {
    assert!(!live_preview_enabled(
        LiveEntryKind::Assistant,
        Platform {
            is_windows: true,
            wt_session: false,
        }
    ));
    assert!(!live_preview_enabled(
        LiveEntryKind::Assistant,
        Platform {
            is_windows: false,
            wt_session: true,
        }
    ));
    assert!(live_preview_enabled(
        LiveEntryKind::Assistant,
        Platform {
            is_windows: false,
            wt_session: false,
        }
    ));
}

#[test]
fn bash_progress_remains_live_on_windows() {
    assert!(live_preview_enabled(
        LiveEntryKind::Bash,
        Platform {
            is_windows: true,
            wt_session: true,
        }
    ));
}

#[test]
fn main_screen_restore_only_disables_bracketed_paste() {
    let mut output = Vec::new();

    picopilot::screen_model::restore_main_screen(&mut output)
        .expect("main-screen restore should succeed");

    assert_eq!(output, b"\x1b[?2004l");
    assert!(!output.windows(8).any(|window| window == b"\x1b[?1049l"));
}
