//! Non-interactive `-p/--print` mode: send one prompt, wait for idle, print the final answer.

use std::io::{IsTerminal, Read};
use std::time::Instant;

use github_copilot_sdk::session_events::{
    AssistantMessageData, AssistantUsageData, SessionErrorData, SessionWarningData,
};

use crate::config::OutputFormat;
use crate::runtime::AppRuntime;

/// Joins piped stdin (if any) with the prompt argument, like `cat file | claude -p "query"`.
/// With a prompt argument, a pipe that stays silent briefly is ignored rather than awaited.
pub fn read_prompt(argument: Option<&str>) -> std::io::Result<String> {
    let argument = argument.unwrap_or_default().trim();
    let mut piped = Vec::new();
    if !std::io::stdin().is_terminal() {
        let (sender, chunks) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(read @ 1..) = std::io::stdin().read(&mut buffer) {
                if sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        let first = if argument.is_empty() {
            chunks.recv().ok()
        } else {
            chunks
                .recv_timeout(std::time::Duration::from_millis(200))
                .ok()
        };
        if let Some(chunk) = first {
            piped.extend(chunk);
            piped.extend(chunks.iter().flatten());
        }
    }
    Ok(join_prompt(
        String::from_utf8_lossy(&piped).trim(),
        argument,
    ))
}

fn join_prompt(piped: &str, argument: &str) -> String {
    match (piped.is_empty(), argument.is_empty()) {
        (true, _) => argument.to_string(),
        (false, true) => piped.to_string(),
        (false, false) => format!("{piped}\n\n{argument}"),
    }
}

/// Outcome of a print-mode turn.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub result: String,
    pub error: Option<String>,
    pub num_turns: u32,
    /// Prompt tokens of the last model call (the context actually sent).
    pub input_tokens: i64,
    pub output_tokens: i64,
}

impl Outcome {
    pub fn to_json(&self, session_id: &str, duration_ms: u128) -> serde_json::Value {
        let is_error = self.error.is_some();
        serde_json::json!({
            "type": "result",
            "subtype": if is_error { "error_during_execution" } else { "success" },
            "is_error": is_error,
            "result": self.error.as_deref().unwrap_or(&self.result),
            "session_id": session_id,
            "duration_ms": duration_ms,
            "num_turns": self.num_turns,
            "usage": {"input_tokens": self.input_tokens, "output_tokens": self.output_tokens},
        })
    }
}

/// One `stream-json` line for an assistant message, in Claude's content-block shape.
fn assistant_line(data: &AssistantMessageData, session_id: &str) -> serde_json::Value {
    let mut content = Vec::new();
    if !data.content.is_empty() {
        content.push(serde_json::json!({"type": "text", "text": data.content}));
    }
    for tool in data.tool_requests.iter().flatten() {
        content.push(serde_json::json!({
            "type": "tool_use", "id": tool.tool_call_id, "name": tool.name,
            "input": tool.arguments.clone().unwrap_or_default(),
        }));
    }
    serde_json::json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": content},
        "session_id": session_id,
    })
}

/// Runs one prompt to completion. Permission prompts are denied unless
/// `--dangerously-skip-permissions` approved them already in the gate.
pub async fn run(mut runtime: AppRuntime, prompt: String, format: OutputFormat) -> bool {
    // Closing the approval channel makes the gate reject anything that needs a human.
    runtime.permission_requests.close();
    let started = Instant::now();
    let mut events = runtime.session.subscribe();
    let mut outcome = Outcome::default();
    let session_id = runtime.session.id().to_string();
    let streaming = format == OutputFormat::StreamJson;
    if streaming {
        println!(
            "{}",
            serde_json::json!({
                "type": "system", "subtype": "init",
                "cwd": runtime.working_directory, "session_id": session_id,
                "model": runtime.active_model_options.model,
                "tools": runtime.active_toolset.available_tools(),
            })
        );
    }
    let message = crate::runtime::prompt_message(prompt, &runtime.working_directory);
    match runtime.session.send(message).await {
        Err(error) => outcome.error = Some(error.to_string()),
        Ok(_) => loop {
            let Ok(event) = events.recv().await else {
                outcome.error = Some("event stream closed".to_string());
                break;
            };
            crate::claude_hooks::on_session_event(&runtime.claude_hooks, &session_id, &event);
            let top_level = event.agent_id.is_none();
            match event.event_type.as_str() {
                "assistant.message" if top_level => {
                    if let Some(data) = event.typed_data::<AssistantMessageData>() {
                        outcome.num_turns += 1;
                        if streaming {
                            println!("{}", assistant_line(&data, &session_id));
                        }
                        if !data.content.trim().is_empty() {
                            outcome.result = data.content;
                        }
                    }
                }
                "assistant.usage" if top_level => {
                    if let Some(data) = event.typed_data::<AssistantUsageData>() {
                        outcome.input_tokens = data.input_tokens.unwrap_or_default();
                        outcome.output_tokens += data.output_tokens.unwrap_or_default();
                    }
                }
                "session.error" if !event.is_transient_error() => {
                    outcome.error = event
                        .typed_data::<SessionErrorData>()
                        .map(|data| data.message)
                        .or(Some("session error".to_string()));
                }
                "session.warning" => {
                    // A hook-blocked prompt runs no turn; Claude prints the block as the result.
                    if let Some(data) = event.typed_data::<SessionWarningData>() {
                        if data.warning_type == "policy_blocked" {
                            outcome.result = format!(
                                "UserPromptSubmit operation blocked by hook: {}",
                                data.message
                            );
                        }
                    }
                }
                "session.idle" => break,
                _ => {}
            }
        },
    }
    let ok = outcome.error.is_none();
    match format {
        OutputFormat::Text => match &outcome.error {
            None => println!("{}", outcome.result),
            Some(error) => eprintln!("picopilot: {error}"),
        },
        OutputFormat::Json | OutputFormat::StreamJson => println!(
            "{}",
            outcome.to_json(&session_id, started.elapsed().as_millis())
        ),
    }
    let _ = runtime.session.disconnect().await;
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_piped_input_before_the_prompt() {
        assert_eq!(join_prompt("", "q"), "q");
        assert_eq!(join_prompt("data", ""), "data");
        assert_eq!(join_prompt("data", "q"), "data\n\nq");
    }

    #[test]
    fn json_result_matches_claude_shape() {
        let outcome = Outcome {
            result: "hi".into(),
            error: None,
            num_turns: 1,
            ..Outcome::default()
        };
        let json = outcome.to_json("s1", 5);
        assert_eq!(json["type"], "result");
        assert_eq!(json["subtype"], "success");
        assert_eq!(json["is_error"], false);
        assert_eq!(json["result"], "hi");
        assert_eq!(json["session_id"], "s1");
    }
}
