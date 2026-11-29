//! Lean replacements for the runtime's shell, `view`, `edit` and `create` tools: one-line
//! descriptions, minimal schemas, and capped results, so they cost little context. They keep the
//! built-in names, so rendering, permission rules and the tool picker treat them as before.

use std::io::{Read as _, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use copilot_sdk::tool::ToolHandler;
use copilot_sdk::types::{
    PermissionRequestData, PermissionRequestKind, Tool, ToolInvocation, ToolResult,
    ToolResultExpanded,
};
use serde_json::{json, Value};

use crate::toolset::{Toolset, SHELL_TOOL};

/// Lines `view` returns when no `limit` is given.
const READ_LINES: usize = 400;
/// Byte cap on one `view` result.
const READ_BYTES: usize = 16 * 1024;
/// Lines of shell output kept from the start and from the end.
const SHELL_HEAD_LINES: usize = 50;
const SHELL_TAIL_LINES: usize = 150;
/// Byte cap on one shell result.
const SHELL_BYTES: usize = 8 * 1024;
/// Characters kept from a single long line.
const LINE_CHARS: usize = 1_000;
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 1_800;

/// The overriding definitions for the selected tools among shell, `view`, `edit`, `create`.
pub fn definitions(working_directory: &Path, toolset: Toolset) -> Vec<Tool> {
    let root = Arc::new(working_directory.to_path_buf());
    let mut tools = Vec::new();
    if toolset.contains(SHELL_TOOL) {
        tools.push(
            Tool::new(SHELL_TOOL)
                .with_description(
                    "Run a shell command in the project directory. Long output is cut; the \
                     full output is saved to a file you can view.",
                )
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string"},
                        "timeout": {"type": "integer", "description": "Seconds (default 120)"}
                    },
                    "required": ["command"]
                }))
                .with_handler(Arc::new(Shell(root.clone()))),
        );
    }
    if toolset.contains("view") {
        tools.push(
            Tool::new("view")
                .with_description("Read a text file (400 lines by default) or list a directory.")
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "offset": {"type": "integer", "description": "First line, 1-based"},
                        "limit": {"type": "integer", "description": "Number of lines"}
                    },
                    "required": ["path"]
                }))
                .with_idempotent(true)
                .with_handler(Arc::new(View(root.clone()))),
        );
    }
    if toolset.contains("edit") {
        tools.push(
            Tool::new("edit")
                .with_description(
                    "Replace old_string, which must occur exactly once in the file, with \
                     new_string.",
                )
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "old_string": {"type": "string"},
                        "new_string": {"type": "string"}
                    },
                    "required": ["path", "old_string", "new_string"]
                }))
                .with_handler(Arc::new(Edit(root.clone()))),
        );
    }
    if toolset.contains("create") {
        tools.push(
            Tool::new("create")
                .with_description("Write a whole file, creating or overwriting it.")
                .with_parameters(json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["path", "content"]
                }))
                .with_handler(Arc::new(Create(root))),
        );
    }
    tools
        .into_iter()
        .map(|tool| tool.with_overrides_built_in_tool(true))
        .collect()
}

fn resolve(root: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn success(text: impl Into<String>) -> Result<ToolResult, copilot_sdk::Error> {
    Ok(ToolResult::Text(text.into()))
}

fn failure(text: impl Into<String>) -> Result<ToolResult, copilot_sdk::Error> {
    let text = text.into();
    let mut result = ToolResultExpanded::new(text.clone(), "failure");
    result.error = Some(text);
    Ok(ToolResult::Expanded(result))
}

fn string_arg<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn usize_arg(arguments: &Value, key: &str) -> Option<usize> {
    arguments
        .get(key)
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str()?.trim().parse().ok())
        })
        .map(|value| value as usize)
}

fn clip_line(line: &str) -> String {
    match line.char_indices().nth(LINE_CHARS) {
        Some((cut, _)) => format!("{}… [line cut]", &line[..cut]),
        None => line.to_string(),
    }
}

struct View(Arc<PathBuf>);

#[async_trait]
impl ToolHandler for View {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, copilot_sdk::Error> {
        let arguments = &invocation.arguments;
        let Some(path) = string_arg(arguments, "path") else {
            return failure("missing path");
        };
        let path = resolve(&self.0, path);
        if path.is_dir() {
            return list_directory(&path);
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => return failure(format!("cannot read {}: {error}", path.display())),
        };
        if bytes[..bytes.len().min(8 * 1024)].contains(&0) {
            return failure(format!("{} is a binary file", path.display()));
        }
        let text = String::from_utf8_lossy(&bytes);
        let offset = usize_arg(arguments, "offset").unwrap_or(1).max(1);
        let limit = usize_arg(arguments, "limit").unwrap_or(READ_LINES).max(1);
        success(read_window(&text, offset, limit))
    }
}

/// Lines `offset..offset+limit` (1-based) of `text`, cut to [`READ_BYTES`], with a note telling
/// how to continue when lines remain.
fn read_window(text: &str, offset: usize, limit: usize) -> String {
    let total = text.lines().count();
    if total == 0 {
        return "(empty file)".to_string();
    }
    if offset > total {
        return format!("offset {offset} is past the end ({total} lines)");
    }
    let mut out = String::new();
    let mut next = offset;
    for line in text.lines().skip(offset - 1).take(limit) {
        let line = clip_line(line);
        if !out.is_empty() && out.len() + line.len() + 1 > READ_BYTES {
            break;
        }
        out.push_str(&line);
        out.push('\n');
        next += 1;
    }
    if next <= total {
        out.push_str(&format!(
            "[lines {offset}-{} of {total}; use offset={next} to continue]",
            next - 1
        ));
    }
    out
}

fn list_directory(path: &Path) -> Result<ToolResult, copilot_sdk::Error> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return failure(format!("cannot list {}: {error}", path.display())),
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                name + "/"
            } else {
                name
            }
        })
        .collect();
    names.sort();
    let total = names.len();
    names.truncate(READ_LINES);
    let mut out = names.join("\n");
    if total > READ_LINES {
        out.push_str(&format!("\n[{READ_LINES} of {total} entries]"));
    }
    success(out)
}

struct Edit(Arc<PathBuf>);

#[async_trait]
impl ToolHandler for Edit {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, copilot_sdk::Error> {
        let arguments = &invocation.arguments;
        let (Some(path), Some(old), Some(new)) = (
            string_arg(arguments, "path"),
            string_arg(arguments, "old_string"),
            string_arg(arguments, "new_string"),
        ) else {
            return failure("path, old_string and new_string are required");
        };
        let path = resolve(&self.0, path);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => return failure(format!("cannot read {}: {error}", path.display())),
        };
        match replace_once(&text, old, new) {
            Ok(updated) => match std::fs::write(&path, updated) {
                Ok(()) => success(format!("Edited {}", path.display())),
                Err(error) => failure(format!("cannot write {}: {error}", path.display())),
            },
            Err(message) => failure(message),
        }
    }
}

/// `text` with the single occurrence of `old` replaced by `new`. Matches `\n` in `old` against
/// `\r\n` in a CRLF file.
fn replace_once(text: &str, old: &str, new: &str) -> Result<String, String> {
    if old.is_empty() {
        return Err("old_string is empty; use create to write a new file".to_string());
    }
    let (old, new) = if !text.contains(old) && text.contains("\r\n") && !old.contains('\r') {
        (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
    } else {
        (old.to_string(), new.to_string())
    };
    match text.matches(old.as_str()).count() {
        0 => Err("old_string not found; view the file and copy the text exactly".to_string()),
        1 => Ok(text.replacen(old.as_str(), &new, 1)),
        count => Err(format!(
            "old_string occurs {count} times; include more surrounding text"
        )),
    }
}

struct Create(Arc<PathBuf>);

#[async_trait]
impl ToolHandler for Create {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, copilot_sdk::Error> {
        let arguments = &invocation.arguments;
        let (Some(path), Some(content)) = (
            string_arg(arguments, "path"),
            string_arg(arguments, "content"),
        ) else {
            return failure("path and content are required");
        };
        let path = resolve(&self.0, path);
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                return failure(format!("cannot create {}: {error}", parent.display()));
            }
        }
        match std::fs::write(&path, content) {
            Ok(()) => success(format!(
                "Wrote {} lines to {}",
                content.lines().count(),
                path.display()
            )),
            Err(error) => failure(format!("cannot write {}: {error}", path.display())),
        }
    }
}

struct Shell(Arc<PathBuf>);

#[async_trait]
impl ToolHandler for Shell {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, copilot_sdk::Error> {
        let arguments = &invocation.arguments;
        let Some(command) = string_arg(arguments, "command") else {
            return failure("missing command");
        };
        let timeout = arguments
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        match run_shell(&self.0, command, Duration::from_secs(timeout)).await {
            Ok(output) => success(output),
            Err(error) => failure(format!("could not run the command: {error}")),
        }
    }
}

static LOG_COUNTER: AtomicU64 = AtomicU64::new(0);

fn log_path() -> PathBuf {
    let count = LOG_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("picopilot-{}-{count}.log", std::process::id()))
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> tokio::process::Command {
    let mut shell = tokio::process::Command::new("bash");
    shell.arg("-c").arg(command).process_group(0);
    shell
}

#[cfg(windows)]
fn shell_command(command: &str) -> tokio::process::Command {
    powershell_command("powershell", command)
}

/// `program` (Windows PowerShell or `pwsh`) running `command` without a profile or prompts.
#[cfg(any(windows, test))]
fn powershell_command(program: &str, command: &str) -> tokio::process::Command {
    let mut shell = tokio::process::Command::new(program);
    shell.args(["-NoProfile", "-NonInteractive", "-Command", command]);
    shell
}

#[cfg(not(windows))]
fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        let _ = std::process::Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .status();
    }
    let _ = child.start_kill();
}

#[cfg(windows)]
fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .status();
    }
    let _ = child.start_kill();
}

/// Runs `command` with stdout and stderr merged into a log file, and returns the capped output
/// followed by the exit status.
async fn run_shell(root: &Path, command: &str, timeout: Duration) -> std::io::Result<String> {
    run_in_shell(shell_command(command), root, timeout).await
}

async fn run_in_shell(
    mut shell: tokio::process::Command,
    root: &Path,
    timeout: Duration,
) -> std::io::Result<String> {
    let path = log_path();
    let log = std::fs::File::create(&path)?;
    shell
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .kill_on_drop(true);
    let mut child = shell.spawn()?;
    drop(shell);
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => Some(status?),
        Err(_) => {
            kill_tree(&mut child);
            let _ = child.wait().await;
            None
        }
    };
    let (text, size) = read_log(&path)?;
    let (mut output, cut) = cap_output(&text, size);
    if cut {
        output.push_str(&format!("\n[full output: {}]", path.display()));
    } else {
        let _ = std::fs::remove_file(&path);
    }
    match status {
        None => output.push_str(&format!("\n[timed out after {}s]", timeout.as_secs())),
        Some(status) if !status.success() => match status.code() {
            Some(code) => output.push_str(&format!("\n[exit code {code}]")),
            None => output.push_str("\n[killed by a signal]"),
        },
        Some(_) if output.trim().is_empty() => output = "(no output)".to_string(),
        Some(_) => {}
    }
    Ok(output)
}

/// The log's text, reading at most the first and last 64 KiB of a large file, and its size.
fn read_log(path: &Path) -> std::io::Result<(String, u64)> {
    const EDGE: u64 = 64 * 1024;
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size <= 4 * EDGE {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        return Ok((String::from_utf8_lossy(&bytes).into_owned(), size));
    }
    let mut head = vec![0; EDGE as usize];
    file.read_exact(&mut head)?;
    file.seek(SeekFrom::End(-(EDGE as i64)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    Ok((
        format!(
            "{}\n…\n{}",
            String::from_utf8_lossy(&head),
            String::from_utf8_lossy(&tail)
        ),
        size,
    ))
}

/// Keeps the first [`SHELL_HEAD_LINES`] and last [`SHELL_TAIL_LINES`] lines within
/// [`SHELL_BYTES`]. Returns the text and whether anything was cut.
fn cap_output(text: &str, size: u64) -> (String, bool) {
    let lines: Vec<String> = text.lines().map(clip_line).collect();
    let fits = size as usize <= SHELL_BYTES
        && lines.len() <= SHELL_HEAD_LINES + SHELL_TAIL_LINES
        && lines.iter().map(|line| line.len() + 1).sum::<usize>() <= SHELL_BYTES;
    if fits {
        return (
            lines.join("\n"),
            lines.iter().any(|line| line.ends_with("[line cut]")),
        );
    }
    let half = SHELL_BYTES / 2;
    let mut head = Vec::new();
    let mut used = 0;
    for line in lines.iter().take(SHELL_HEAD_LINES) {
        if used + line.len() + 1 > half / 2 {
            break;
        }
        used += line.len() + 1;
        head.push(line.as_str());
    }
    let mut tail = Vec::new();
    let mut used = 0;
    for line in lines.iter().skip(head.len()).rev().take(SHELL_TAIL_LINES) {
        if used + line.len() + 1 > half + half / 2 {
            break;
        }
        used += line.len() + 1;
        tail.push(line.as_str());
    }
    tail.reverse();
    let omitted = lines.len() - head.len() - tail.len();
    let mut out = head.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!("[… {omitted} lines cut …]\n"));
    out.push_str(&tail.join("\n"));
    (out, true)
}

/// Maps a permission request for one of these tools to the request the matching built-in
/// would send (shell, read or write, with a diff for writes), so rules, trust and prompts apply
/// unchanged. Other requests return `None`.
pub fn builtin_request(data: &PermissionRequestData, root: &Path) -> Option<PermissionRequestData> {
    if data.kind != Some(PermissionRequestKind::CustomTool) {
        return None;
    }
    let tool = find_key(&data.extra, "toolName")?.as_str()?.to_string();
    let empty = json!({});
    let args = find_key(&data.extra, "args").unwrap_or(&empty);
    let path = string_arg(args, "path").map(|path| resolve(root, path));
    let path_text = path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (kind, extra) = match tool.as_str() {
        name if name == SHELL_TOOL => (
            PermissionRequestKind::Shell,
            json!({"toolName": tool, "fullCommandText": string_arg(args, "command").unwrap_or_default()}),
        ),
        "view" => (
            PermissionRequestKind::Read,
            json!({"toolName": tool, "path": path_text}),
        ),
        "edit" | "create" => {
            let old = path
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .unwrap_or_default();
            let new = if tool == "edit" {
                replace_once(
                    &old,
                    string_arg(args, "old_string").unwrap_or_default(),
                    string_arg(args, "new_string").unwrap_or_default(),
                )
                .ok()
            } else {
                string_arg(args, "content").map(str::to_string)
            };
            let diff = new
                .map(|new| {
                    similar::TextDiff::from_lines(&old, &new)
                        .unified_diff()
                        .header(&path_text, &path_text)
                        .to_string()
                })
                .unwrap_or_default();
            (
                PermissionRequestKind::Write,
                json!({"toolName": tool, "path": path_text, "diff": diff}),
            )
        }
        _ => return None,
    };
    Some(PermissionRequestData {
        kind: Some(kind),
        extra,
        ..data.clone()
    })
}

fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(object) => object
            .get(key)
            .or_else(|| object.values().find_map(|child| find_key(child, key))),
        Value::Array(items) => items.iter().find_map(|child| find_key(child, key)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_window_and_says_how_to_continue() {
        let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        assert_eq!(
            read_window(&text, 3, 2),
            "line 3\nline 4\n[lines 3-4 of 10; use offset=5 to continue]"
        );
        assert_eq!(read_window(&text, 9, 5), "line 9\nline 10\n");
        assert!(read_window(&text, 11, 5).contains("past the end"));
    }

    #[test]
    fn replaces_exactly_one_occurrence() {
        assert_eq!(replace_once("a b c", "b", "x").unwrap(), "a x c");
        assert!(replace_once("a b b", "b", "x")
            .unwrap_err()
            .contains("2 times"));
        assert!(replace_once("a", "z", "x")
            .unwrap_err()
            .contains("not found"));
        assert_eq!(
            replace_once("one\r\ntwo\r\n", "one\ntwo", "1\n2").unwrap(),
            "1\r\n2\r\n"
        );
    }

    #[test]
    fn keeps_head_and_tail_of_long_output() {
        let text: String = (1..=1000).map(|n| format!("out {n}\n")).collect();
        let (output, cut) = cap_output(&text, text.len() as u64);
        assert!(cut);
        assert!(output.starts_with("out 1\n"));
        assert!(output.ends_with("out 1000"));
        assert!(output.contains("lines cut"));
        assert!(output.len() <= SHELL_BYTES + 64);
        let (short, cut) = cap_output("hi\n", 3);
        assert_eq!((short.as_str(), cut), ("hi", false));
    }

    #[test]
    fn maps_custom_tool_requests_to_builtin_requests() {
        let root = std::env::temp_dir().join(format!("pp-lean-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        let request = |tool: &str, args: Value| PermissionRequestData {
            kind: Some(PermissionRequestKind::CustomTool),
            extra: json!({"permissionRequest": {"kind": "custom-tool", "toolName": tool, "args": args}}),
            ..Default::default()
        };

        let shell = builtin_request(&request(SHELL_TOOL, json!({"command": "ls"})), &root).unwrap();
        assert_eq!(shell.kind, Some(PermissionRequestKind::Shell));
        assert_eq!(shell.extra["fullCommandText"], "ls");

        let edit = builtin_request(
            &request(
                "edit",
                json!({"path": "a.txt", "old_string": "hello", "new_string": "bye"}),
            ),
            &root,
        )
        .unwrap();
        assert_eq!(edit.kind, Some(PermissionRequestKind::Write));
        assert_eq!(
            edit.extra["path"],
            root.join("a.txt").to_string_lossy().as_ref()
        );
        assert!(edit.extra["diff"].as_str().unwrap().contains("+bye"));

        let view = builtin_request(&request("view", json!({"path": "a.txt"})), &root).unwrap();
        assert_eq!(view.kind, Some(PermissionRequestKind::Read));
        assert!(builtin_request(&request("other", json!({})), &root).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn runs_shell_commands_with_merged_output_and_exit_code() {
        let root = std::env::temp_dir();
        let output = run_shell(
            &root,
            "echo out; echo err >&2; exit 3",
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(output, "out\nerr\n[exit code 3]");
        let output = run_shell(&root, "sleep 5", Duration::from_millis(200))
            .await
            .unwrap();
        assert!(output.contains("timed out"));
    }

    /// The PowerShell invocation used on Windows, run with `pwsh` where it is installed.
    #[tokio::test]
    async fn runs_powershell_commands_with_merged_output_and_exit_code() {
        let Some(pwsh) = ["pwsh", "pwsh.exe", "powershell.exe"]
            .into_iter()
            .find(|program| {
                std::process::Command::new(program)
                    .args(["-NoProfile", "-Command", "Write-Output probe"])
                    .output()
                    // Wine's stub powershell.exe succeeds without running anything.
                    .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "probe")
            })
        else {
            eprintln!("skipped: no PowerShell found");
            return;
        };
        let root = std::env::temp_dir();
        let run = |command: &str, timeout: Duration| {
            let shell = powershell_command(pwsh, command);
            #[cfg(not(windows))]
            let shell = {
                let mut shell = shell;
                shell.process_group(0);
                shell
            };
            run_in_shell(shell, &root, timeout)
        };

        let output = run(
            "Write-Output out; [Console]::Error.WriteLine('err'); exit 3",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(output.replace('\r', ""), "out\nerr\n[exit code 3]");

        let output = run(
            "1..1000 | ForEach-Object { \"line $_\" }",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert!(output.starts_with("line 1\n") && output.contains("lines cut"));
        assert!(output.contains("line 1000\n[full output: "), "{output}");

        let output = run("Start-Sleep -Seconds 20", Duration::from_secs(2))
            .await
            .unwrap();
        assert!(output.contains("timed out"), "{output}");
    }
}
