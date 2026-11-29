//! Claude Code hooks (`hooks` in `.claude/settings*.json`) run through the SDK hook callback, so
//! their exit codes and output follow Claude's rules exactly: exit 2 blocks with stderr as the
//! reason; on exit 0, JSON output (`decision`, `hookSpecificOutput`) is honored, and plain stdout
//! is added as context for `UserPromptSubmit` and `SessionStart`. `Notification` and
//! `PreCompact` have no SDK callback; picopilot fires them itself (see [`ClaudeHooks::notify`]).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use github_copilot_sdk::hooks::{
    AgentStopInput, AgentStopOutput, HookContext, PostToolUseInput, PostToolUseOutput,
    PreToolUseInput, PreToolUseOutput, SessionEndInput, SessionEndOutput, SessionHooks,
    SessionStartInput, SessionStartOutput, SubagentStopInput, SubagentStopOutput,
    UserPromptSubmittedInput, UserPromptSubmittedOutput,
};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Command {
    command: String,
    timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Group {
    matcher: String,
    commands: Vec<Command>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeHooks {
    project: PathBuf,
    events: Vec<(String, Group)>,
}

/// Result of one hook command.
#[derive(Debug, Default, PartialEq, Eq)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// What a set of hook runs asks for, in Claude's terms.
#[derive(Debug, Default, PartialEq)]
struct Verdict {
    /// `Some(reason)` when a hook blocked (exit 2, `decision: "block"`, or a deny).
    block: Option<String>,
    permission: Option<(String, Option<String>)>,
    context: Vec<String>,
    updated_input: Option<Value>,
}

/// Copilot tool names as Claude names them, for matchers and hook input.
fn claude_tool_name(tool: &str) -> String {
    match tool {
        "bash" | "powershell" => "Bash",
        "view" => "Read",
        "edit" | "apply_patch" => "Edit",
        "create" => "Write",
        "grep" => "Grep",
        "glob" => "Glob",
        "task" => "Task",
        "ask_user" => "AskUserQuestion",
        "skill" => "Skill",
        other => return other.to_string(),
    }
    .to_string()
}

/// Claude matchers: empty or `*` match all; `A|B` alternatives; `.*`/`*` wildcards.
fn matches(matcher: &str, tool: &str) -> bool {
    let matcher = matcher.trim();
    matcher.is_empty()
        || matcher == "*"
        || matcher
            .split('|')
            .any(|alternative| crate::rules::wildcard(&alternative.replace(".*", "*"), tool))
}

impl ClaudeHooks {
    /// Hooks from settings documents (lowest precedence first); `None` when there are none or
    /// any document sets `disableAllHooks`.
    pub fn from_settings(settings: &[Value], project: &Path) -> Option<Self> {
        if settings
            .iter()
            .any(|document| document["disableAllHooks"] == true)
        {
            return None;
        }
        let mut events = Vec::new();
        for document in settings {
            for (event, groups) in document["hooks"].as_object().into_iter().flatten() {
                for group in groups.as_array().into_iter().flatten() {
                    let commands = group["hooks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|hook| hook["type"].as_str().unwrap_or("command") == "command")
                        .filter_map(|hook| {
                            Some(Command {
                                command: hook["command"].as_str()?.to_string(),
                                timeout: Duration::from_secs(
                                    hook["timeout"].as_u64().unwrap_or(60),
                                ),
                            })
                        })
                        .collect::<Vec<_>>();
                    if !commands.is_empty() {
                        let matcher = group["matcher"].as_str().unwrap_or_default().to_string();
                        events.push((event.clone(), Group { matcher, commands }));
                    }
                }
            }
        }
        (!events.is_empty()).then(|| Self {
            project: project.to_path_buf(),
            events,
        })
    }

    async fn run(&self, event: &str, tool: Option<&str>, input: Value) -> Verdict {
        let mut verdict = Verdict::default();
        for (name, group) in &self.events {
            if name != event || tool.is_some_and(|tool| !matches(&group.matcher, tool)) {
                continue;
            }
            for command in &group.commands {
                let run = self.execute(command, &input).await;
                interpret(event, run, &mut verdict);
            }
        }
        verdict
    }

    async fn execute(&self, command: &Command, input: &Value) -> Run {
        let mut process = if cfg!(windows) {
            let mut process = tokio::process::Command::new("cmd");
            process.arg("/C").arg(&command.command);
            process
        } else {
            let mut process = tokio::process::Command::new("sh");
            process.arg("-c").arg(&command.command);
            process
        };
        process
            .current_dir(&self.project)
            .env("CLAUDE_PROJECT_DIR", &self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let Ok(mut child) = process.spawn() else {
            return Run::default();
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.to_string().as_bytes()).await;
        }
        match tokio::time::timeout(command.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => Run {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            },
            _ => Run::default(),
        }
    }

    /// One line per configured command, as `/hooks` shows them.
    pub fn describe(&self) -> Vec<String> {
        self.events
            .iter()
            .flat_map(|(event, group)| {
                let matcher = if group.matcher.is_empty() {
                    "*"
                } else {
                    &group.matcher
                };
                group
                    .commands
                    .iter()
                    .map(move |command| format!("{event} [{matcher}] {}", command.command))
            })
            .collect()
    }

    pub fn has(&self, event: &str) -> bool {
        self.events.iter().any(|(name, _)| name == event)
    }

    /// `Notification`: `kind` is Claude's matcher value (`permission_prompt`, `idle_prompt`).
    pub async fn notify(&self, session_id: &str, kind: &str, message: &str) {
        let fields = json!({"message": message, "notification_type": kind});
        self.run(
            "Notification",
            Some(kind),
            self.input("Notification", session_id, fields),
        )
        .await;
    }

    /// `PreCompact`, with `trigger` `manual` or `auto` (also the matcher value).
    pub async fn pre_compact(&self, session_id: &str, trigger: &str, instructions: &str) {
        let fields = json!({"trigger": trigger, "custom_instructions": instructions});
        self.run(
            "PreCompact",
            Some(trigger),
            self.input("PreCompact", session_id, fields),
        )
        .await;
    }

    fn input(&self, event: &str, session_id: &str, mut fields: Value) -> Value {
        let base = json!({
            "session_id": session_id,
            "transcript_path": "",
            "cwd": self.project,
            "hook_event_name": event,
        });
        if let (Some(fields), Value::Object(base)) = (fields.as_object_mut(), base) {
            fields.extend(base);
        }
        fields
    }
}

/// Applies one run to the verdict, following Claude's exit-code and JSON rules.
fn interpret(event: &str, run: Run, verdict: &mut Verdict) {
    match run.code {
        Some(2) => {
            let reason = if run.stderr.is_empty() {
                format!("{event} hook blocked this")
            } else {
                run.stderr
            };
            verdict.block.get_or_insert(reason);
        }
        Some(0) => {
            let Ok(output) = serde_json::from_str::<Value>(&run.stdout) else {
                if matches!(event, "UserPromptSubmit" | "SessionStart") && !run.stdout.is_empty() {
                    verdict.context.push(run.stdout);
                }
                return;
            };
            let reason = output["reason"].as_str().map(str::to_string);
            if output["decision"] == "block" || output["continue"] == false {
                let reason = reason
                    .or_else(|| output["stopReason"].as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("{event} hook blocked this"));
                verdict.block.get_or_insert(reason);
            }
            let specific = &output["hookSpecificOutput"];
            if let Some(context) = specific["additionalContext"].as_str() {
                verdict.context.push(context.to_string());
            }
            if let Some(decision) = specific["permissionDecision"].as_str() {
                let reason = specific["permissionDecisionReason"]
                    .as_str()
                    .map(str::to_string);
                if decision == "deny" {
                    verdict
                        .block
                        .get_or_insert(reason.clone().unwrap_or_default());
                }
                verdict
                    .permission
                    .get_or_insert((decision.to_string(), reason));
            }
            if !specific["updatedInput"].is_null() {
                verdict.updated_input = Some(specific["updatedInput"].clone());
            }
        }
        _ => {}
    }
}

fn context(verdict: &Verdict) -> Option<String> {
    (!verdict.context.is_empty()).then(|| verdict.context.join("\n"))
}

/// Claude's `tool_input` uses `file_path`; Copilot tools use `path`.
fn claude_tool_input(args: &Value) -> Value {
    let mut input = args.clone();
    if let Some(object) = input.as_object_mut() {
        if let Some(path) = object.get("path").cloned() {
            object.entry("file_path").or_insert(path);
        }
    }
    input
}

#[async_trait]
impl SessionHooks for ClaudeHooks {
    async fn on_pre_tool_use(
        &self,
        input: PreToolUseInput,
        _ctx: HookContext,
    ) -> Option<PreToolUseOutput> {
        let tool = claude_tool_name(&input.tool_name);
        let fields = json!({"tool_name": tool, "tool_input": claude_tool_input(&input.tool_args)});
        let verdict = self
            .run(
                "PreToolUse",
                Some(&tool),
                self.input("PreToolUse", &input.session_id, fields),
            )
            .await;
        let (decision, reason) = match (&verdict.block, &verdict.permission) {
            (Some(reason), _) => (Some("deny".to_string()), Some(reason.clone())),
            (None, Some((decision, reason))) => (Some(decision.clone()), reason.clone()),
            (None, None) => (None, None),
        };
        if decision.is_none() && verdict.context.is_empty() && verdict.updated_input.is_none() {
            return None;
        }
        Some(PreToolUseOutput {
            permission_decision: decision,
            permission_decision_reason: reason,
            modified_args: verdict.updated_input.clone(),
            additional_context: context(&verdict),
            ..Default::default()
        })
    }

    async fn on_post_tool_use(
        &self,
        input: PostToolUseInput,
        _ctx: HookContext,
    ) -> Option<PostToolUseOutput> {
        let tool = claude_tool_name(&input.tool_name);
        let fields = json!({
            "tool_name": tool,
            "tool_input": claude_tool_input(&input.tool_args),
            "tool_response": input.tool_result,
        });
        let mut verdict = self
            .run(
                "PostToolUse",
                Some(&tool),
                self.input("PostToolUse", &input.session_id, fields),
            )
            .await;
        // A PostToolUse block cannot undo the tool; Claude shows the reason to the model.
        verdict.context.extend(verdict.block.take());
        context(&verdict).map(|context| PostToolUseOutput {
            additional_context: Some(context),
            ..Default::default()
        })
    }

    async fn on_user_prompt_submitted(
        &self,
        input: UserPromptSubmittedInput,
        _ctx: HookContext,
    ) -> Option<UserPromptSubmittedOutput> {
        let fields = json!({"prompt": input.prompt});
        let verdict = self
            .run(
                "UserPromptSubmit",
                None,
                self.input("UserPromptSubmit", &input.session_id, fields),
            )
            .await;
        if verdict.block.is_none() && verdict.context.is_empty() {
            return None;
        }
        Some(UserPromptSubmittedOutput {
            additional_context: context(&verdict),
            decision: verdict.block.as_ref().map(|_| "block".to_string()),
            reason: verdict.block.clone(),
            ..Default::default()
        })
    }

    async fn on_session_start(
        &self,
        input: SessionStartInput,
        _ctx: HookContext,
    ) -> Option<SessionStartOutput> {
        let source = match input.source.as_str() {
            "new" | "startup" => "startup",
            other => other,
        };
        let fields = json!({"source": source});
        let verdict = self
            .run(
                "SessionStart",
                Some(source),
                self.input("SessionStart", &input.session_id, fields),
            )
            .await;
        context(&verdict).map(|context| SessionStartOutput {
            additional_context: Some(context),
            ..Default::default()
        })
    }

    async fn on_session_end(
        &self,
        input: SessionEndInput,
        _ctx: HookContext,
    ) -> Option<SessionEndOutput> {
        let fields = json!({"reason": input.reason});
        self.run(
            "SessionEnd",
            None,
            self.input("SessionEnd", &input.session_id, fields),
        )
        .await;
        None
    }

    async fn on_agent_stop(
        &self,
        input: AgentStopInput,
        _ctx: HookContext,
    ) -> Option<AgentStopOutput> {
        let fields = json!({"stop_hook_active": input.stop_hook_active.unwrap_or(false)});
        let verdict = self
            .run("Stop", None, self.input("Stop", &input.session_id, fields))
            .await;
        verdict.block.map(|reason| AgentStopOutput {
            decision: Some("block".to_string()),
            reason: Some(reason),
        })
    }

    async fn on_subagent_stop(
        &self,
        input: SubagentStopInput,
        _ctx: HookContext,
    ) -> Option<SubagentStopOutput> {
        let fields = json!({"stop_hook_active": false, "agent_type": input.agent_type});
        let verdict = self
            .run(
                "SubagentStop",
                None,
                self.input("SubagentStop", &input.session_id, fields),
            )
            .await;
        verdict.block.map(|reason| SubagentStopOutput {
            decision: Some("block".to_string()),
            reason: Some(reason),
            ..Default::default()
        })
    }
}

/// Claude's `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` (1-100) as a context fraction.
pub fn autocompact_override() -> Option<f64> {
    let percent: f64 = std::env::var("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (1.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

/// Runtime background-compaction threshold, and the threshold at which picopilot compacts
/// between turns itself. With `PreCompact` hooks, picopilot compacts first so the hook runs
/// before compaction, as in Claude; the runtime's compaction stays as a mid-turn safety net.
pub fn compaction_plan(
    hooks: Option<&ClaudeHooks>,
    override_threshold: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    const RUNTIME_DEFAULT: f64 = 0.80;
    const SAFETY_NET: f64 = 0.94;
    if hooks.is_some_and(|hooks| hooks.has("PreCompact")) {
        let own = override_threshold
            .unwrap_or(RUNTIME_DEFAULT)
            .min(SAFETY_NET - 0.01);
        (Some(SAFETY_NET), Some(own))
    } else {
        (override_threshold.map(|t| t.min(SAFETY_NET)), None)
    }
}

/// True for a `session.compaction_start` the runtime began on its own (not `/compact`).
fn is_auto_compaction(event: &github_copilot_sdk::types::SessionEvent) -> bool {
    use github_copilot_sdk::session_events::{CompactionTrigger, SessionCompactionStartData};
    event.event_type == "session.compaction_start"
        && event
            .typed_data::<SessionCompactionStartData>()
            .and_then(|data| data.trigger)
            != Some(CompactionTrigger::Manual)
}

/// Fires Claude's `PreCompact` (`auto`) hook for runtime-initiated compaction. The runtime
/// offers no pre-compaction callback, so the hook runs alongside the compaction.
pub fn on_session_event(
    hooks: &Option<std::sync::Arc<ClaudeHooks>>,
    session_id: &str,
    event: &github_copilot_sdk::types::SessionEvent,
) {
    if let (Some(hooks), true) = (hooks.clone(), is_auto_compaction(event)) {
        let session_id = session_id.to_string();
        tokio::spawn(async move { hooks.pre_compact(&session_id, "auto", "").await });
    }
}

/// Hooks for `project` from Claude settings, with the settings files that define them.
pub fn for_project(project: &Path) -> Option<std::sync::Arc<ClaudeHooks>> {
    let settings = crate::settings::load(project, crate::settings::home_dir().as_deref());
    ClaudeHooks::from_settings(&settings, project).map(std::sync::Arc::new)
}

/// Copilot-native hook roots to keep when the runtime's own file-hook discovery is disabled.
pub fn native_hook_directories(project: &Path) -> Vec<PathBuf> {
    [project.join(".github/hooks")]
        .into_iter()
        .filter(|path| path.is_dir())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(code: i32, stdout: &str, stderr: &str) -> Run {
        Run {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn interprets_claude_exit_codes_and_output() {
        let mut verdict = Verdict::default();
        interpret(
            "UserPromptSubmit",
            run(0, "plain context", ""),
            &mut verdict,
        );
        interpret(
            "UserPromptSubmit",
            run(
                0,
                r#"{"hookSpecificOutput":{"additionalContext":"json context"}}"#,
                "",
            ),
            &mut verdict,
        );
        assert_eq!(verdict.context, ["plain context", "json context"]);
        interpret(
            "PreToolUse",
            run(0, "ignored plain stdout", ""),
            &mut verdict,
        );
        assert_eq!(verdict.context.len(), 2);
        interpret("PreToolUse", run(1, "", "non-blocking"), &mut verdict);
        assert_eq!(verdict.block, None);
        interpret("PreToolUse", run(2, "", "no rm"), &mut verdict);
        assert_eq!(verdict.block.as_deref(), Some("no rm"));

        let mut denied = Verdict::default();
        interpret(
            "PreToolUse",
            run(
                0,
                r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"nope"}}"#,
                "",
            ),
            &mut denied,
        );
        assert_eq!(denied.block.as_deref(), Some("nope"));
        let mut stop = Verdict::default();
        interpret(
            "Stop",
            run(0, r#"{"decision":"block","reason":"keep going"}"#, ""),
            &mut stop,
        );
        assert_eq!(stop.block.as_deref(), Some("keep going"));
    }

    #[test]
    fn only_runtime_initiated_compaction_is_auto() {
        let event = |trigger: Value| github_copilot_sdk::types::SessionEvent {
            id: "e".into(),
            timestamp: "2026-11-29T00:00:00Z".into(),
            parent_id: None,
            ephemeral: None,
            agent_id: None,
            debug_cli_received_at_ms: None,
            debug_ws_forwarded_at_ms: None,
            event_type: "session.compaction_start".into(),
            data: json!({ "trigger": trigger }),
        };
        assert!(is_auto_compaction(&event(json!("threshold"))));
        assert!(is_auto_compaction(&event(json!("context_limit_retry"))));
        assert!(!is_auto_compaction(&event(json!("manual"))));
        let mut other = event(json!("threshold"));
        other.event_type = "session.idle".into();
        assert!(!is_auto_compaction(&other));
    }

    #[test]
    fn plans_compaction_so_pre_compact_runs_first() {
        let settings =
            [json!({"hooks":{"PreCompact":[{"hooks":[{"type":"command","command":"true"}]}]}})];
        let hooks = ClaudeHooks::from_settings(&settings, Path::new("/p")).unwrap();
        assert_eq!(compaction_plan(None, None), (None, None));
        assert_eq!(compaction_plan(None, Some(0.5)), (Some(0.5), None));
        assert_eq!(
            compaction_plan(Some(&hooks), None),
            (Some(0.94), Some(0.80))
        );
        assert_eq!(
            compaction_plan(Some(&hooks), Some(0.02)),
            (Some(0.94), Some(0.02))
        );
    }

    #[test]
    fn matches_claude_matchers() {
        assert!(matches("", "Bash") && matches("*", "Read"));
        assert!(matches("Edit|Write", "Write") && !matches("Edit|Write", "Bash"));
        assert!(matches("mcp__.*", "mcp__echo__secret"));
        assert_eq!(claude_tool_name("create"), "Write");
    }

    #[test]
    fn loads_hooks_and_respects_disable_all() {
        let settings = [
            json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"true"}]}]}}),
        ];
        let hooks = ClaudeHooks::from_settings(&settings, Path::new("/p")).unwrap();
        assert_eq!(hooks.events.len(), 1);
        let disabled = [settings[0].clone(), json!({"disableAllHooks": true})];
        assert!(ClaudeHooks::from_settings(&disabled, Path::new("/p")).is_none());
    }
}
