use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use copilot_sdk::handler::{PermissionHandler, PermissionResult};
use copilot_sdk::types::{PermissionRequestData, PermissionRequestKind, RequestId, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::rules::{PermissionRules, RuleDecision, ToolFamily};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalCategory {
    Shell,
    Task,
    ExternalWrite,
    /// A write inside the project, asked like Claude's default mode unless edits are accepted.
    Edit,
    /// A read or edit that an `ask` permission rule sends to the user.
    File,
    Mcp,
}

impl ApprovalCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Task => "task",
            Self::ExternalWrite => "external write",
            Self::Edit => "file edit",
            Self::File => "file access",
            Self::Mcp => "MCP tool",
        }
    }

    pub fn supports_trust(self) -> bool {
        matches!(self, Self::Shell | Self::Task | Self::Edit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    ApproveOnce,
    Deny,
    Trust,
}

#[derive(Debug)]
pub struct ApprovalRequest {
    pub category: ApprovalCategory,
    pub tool_name: String,
    pub details: String,
    /// The unified diff of a proposed file write, shown in the prompt.
    pub preview: Option<String>,
    pub respond_to: oneshot::Sender<ApprovalDecision>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct PersistedTrust {
    shell: bool,
    task: bool,
    #[serde(default)]
    edit: bool,
}

struct TrustStore {
    directory: PathBuf,
    sessions: Mutex<HashMap<String, PersistedTrust>>,
}

impl TrustStore {
    fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn is_trusted(&self, session_id: &SessionId, category: ApprovalCategory) -> bool {
        let mut sessions = self
            .sessions
            .lock()
            .expect("permission trust lock poisoned");
        let trust = sessions
            .entry(session_id.to_string())
            .or_insert_with(|| self.load(session_id));
        match category {
            ApprovalCategory::Shell => trust.shell,
            ApprovalCategory::Task => trust.task,
            ApprovalCategory::Edit => trust.edit,
            ApprovalCategory::ExternalWrite | ApprovalCategory::File | ApprovalCategory::Mcp => {
                false
            }
        }
    }

    fn trust(&self, session_id: &SessionId, category: ApprovalCategory) -> std::io::Result<()> {
        let mut sessions = self
            .sessions
            .lock()
            .expect("permission trust lock poisoned");
        let trust = sessions
            .entry(session_id.to_string())
            .or_insert_with(|| self.load(session_id));
        match category {
            ApprovalCategory::Shell => trust.shell = true,
            ApprovalCategory::Task => trust.task = true,
            ApprovalCategory::Edit => trust.edit = true,
            ApprovalCategory::ExternalWrite | ApprovalCategory::File | ApprovalCategory::Mcp => {
                return Ok(())
            }
        }
        fs::create_dir_all(&self.directory)?;
        let contents = serde_json::to_vec_pretty(trust).expect("trust state is serializable");
        fs::write(self.path_for(session_id), contents)
    }

    fn load(&self, session_id: &SessionId) -> PersistedTrust {
        fs::read(self.path_for(session_id))
            .ok()
            .and_then(|contents| serde_json::from_slice(&contents).ok())
            .unwrap_or_default()
    }

    fn path_for(&self, session_id: &SessionId) -> PathBuf {
        self.directory
            .join(format!("{}.json", safe_session_filename(session_id)))
    }
}

pub fn permission_handler(
    workspace_root: PathBuf,
    approve_all: bool,
    accept_edits: bool,
    rules: PermissionRules,
) -> (
    Arc<dyn PermissionHandler>,
    mpsc::UnboundedReceiver<ApprovalRequest>,
) {
    let (requests, receiver) = mpsc::unbounded_channel();
    let handler = PermissionGate {
        workspace_root,
        approve_all,
        accept_edits,
        rules,
        requests,
        trust_store: TrustStore::new(default_trust_directory()),
    };
    (Arc::new(handler), receiver)
}

struct PermissionGate {
    workspace_root: PathBuf,
    approve_all: bool,
    /// `--permission-mode acceptEdits`: project writes need no confirmation.
    accept_edits: bool,
    rules: PermissionRules,
    requests: mpsc::UnboundedSender<ApprovalRequest>,
    trust_store: TrustStore,
}

#[async_trait]
impl PermissionHandler for PermissionGate {
    async fn handle(
        &self,
        session_id: SessionId,
        _request_id: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        let data = crate::lean_tools::builtin_request(&data, &self.workspace_root).unwrap_or(data);
        let mut forced_ask = false;
        let decision = match rule_subject(&data, &self.workspace_root) {
            Some((family, subject)) => match self.rules.decide(family, &subject) {
                Some(RuleDecision::Deny) => {
                    return PermissionResult::reject(Some(
                        "denied by a permission rule".to_string(),
                    ))
                }
                Some(RuleDecision::Allow) => return PermissionResult::approve_once(),
                Some(RuleDecision::Ask) => {
                    forced_ask = true;
                    let category = match family {
                        ToolFamily::Bash => ApprovalCategory::Shell,
                        ToolFamily::Task => ApprovalCategory::Task,
                        ToolFamily::Edit | ToolFamily::Read => ApprovalCategory::File,
                        ToolFamily::Mcp => ApprovalCategory::Mcp,
                    };
                    PolicyDecision::Confirm {
                        category,
                        tool_name: first_string(&data.extra, &["toolName", "tool_name", "name"])
                            .unwrap_or_else(|| category.label().to_string()),
                        details: subject,
                    }
                }
                None => classify_request(&data, &self.workspace_root, self.accept_edits),
            },
            None => classify_request(&data, &self.workspace_root, self.accept_edits),
        };
        if self.approve_all && !forced_ask {
            return PermissionResult::approve_once();
        }
        match decision {
            PolicyDecision::Approve => PermissionResult::approve_once(),
            PolicyDecision::Deny(feedback) => PermissionResult::reject(Some(feedback)),
            PolicyDecision::Confirm {
                category,
                tool_name,
                details,
            } => {
                if !forced_ask
                    && category.supports_trust()
                    && self.trust_store.is_trusted(&session_id, category)
                {
                    return PermissionResult::approve_once();
                }

                let (respond_to, response) = oneshot::channel();
                let preview = matches!(
                    category,
                    ApprovalCategory::Edit | ApprovalCategory::ExternalWrite
                )
                .then(|| first_string(&data.extra, &["diff"]))
                .flatten()
                .filter(|diff| !diff.trim().is_empty());
                let request = ApprovalRequest {
                    category,
                    tool_name,
                    details,
                    preview,
                    respond_to,
                };
                if self.requests.send(request).is_err() {
                    return PermissionResult::reject(Some(
                        "picopilot is not available to confirm this operation".to_string(),
                    ));
                }

                match response.await {
                    Ok(ApprovalDecision::ApproveOnce) => PermissionResult::approve_once(),
                    Ok(ApprovalDecision::Deny) => {
                        PermissionResult::reject(Some("denied by user".to_string()))
                    }
                    Ok(ApprovalDecision::Trust) => {
                        if !category.supports_trust() {
                            PermissionResult::reject(Some(
                                "external writes cannot be trusted for the session".to_string(),
                            ))
                        } else if self.trust_store.trust(&session_id, category).is_err() {
                            PermissionResult::reject(Some(
                                "could not persist session trust; operation denied".to_string(),
                            ))
                        } else {
                            PermissionResult::approve_once()
                        }
                    }
                    Err(_) => PermissionResult::reject(Some(
                        "picopilot stopped before confirming this operation".to_string(),
                    )),
                }
            }
        }
    }
}

/// The rule family and subject (command, project-relative path, or task prompt) of a request.
fn rule_subject(
    data: &PermissionRequestData,
    workspace_root: &Path,
) -> Option<(ToolFamily, String)> {
    let tool_name = first_string(&data.extra, &["toolName", "tool_name", "tool", "name"]);
    let family = match data.kind {
        Some(PermissionRequestKind::Mcp) => ToolFamily::Mcp,
        Some(PermissionRequestKind::Shell) => ToolFamily::Bash,
        Some(PermissionRequestKind::Write) => ToolFamily::Edit,
        Some(PermissionRequestKind::Read) => ToolFamily::Read,
        _ => {
            let name = tool_name.as_deref()?;
            if is_task_tool(name) {
                ToolFamily::Task
            } else {
                ToolFamily::of(name).or_else(|| {
                    let lower = name.to_ascii_lowercase();
                    (lower.contains("shell") || lower.contains("bash")).then_some(ToolFamily::Bash)
                })?
            }
        }
    };
    let subject = match family {
        ToolFamily::Mcp => mcp_subject(&data.extra),
        ToolFamily::Bash => request_details(&data.extra, ApprovalCategory::Shell),
        ToolFamily::Task => request_details(&data.extra, ApprovalCategory::Task),
        ToolFamily::Edit | ToolFamily::Read => {
            let path =
                first_string(&data.extra, &["path", "filePath", "file_path"]).unwrap_or_default();
            let path_buf = Path::new(&path);
            path_buf
                .strip_prefix(workspace_root)
                .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                .unwrap_or(path)
        }
    };
    Some((family, subject))
}

fn mcp_subject(extra: &Value) -> String {
    let server = first_string(extra, &["serverName"]).unwrap_or_default();
    let tool = first_string(extra, &["toolName"]).unwrap_or_default();
    // The runtime namespaces tool names as `server-tool`; rules name the raw MCP tool.
    let tool = tool
        .strip_prefix(&format!("{server}-"))
        .unwrap_or(&tool)
        .to_string();
    format!("{server}__{tool}")
}

enum PolicyDecision {
    Approve,
    Deny(String),
    Confirm {
        category: ApprovalCategory,
        tool_name: String,
        details: String,
    },
}

fn classify_request(
    data: &PermissionRequestData,
    workspace_root: &Path,
    accept_edits: bool,
) -> PolicyDecision {
    let tool_name = first_string(
        &data.extra,
        &["toolName", "tool_name", "tool", "name", "identifier"],
    )
    .unwrap_or_else(|| match data.kind {
        Some(PermissionRequestKind::Shell) => "shell".to_string(),
        _ => "unknown tool".to_string(),
    });
    if is_task_tool(&tool_name) {
        return PolicyDecision::Confirm {
            category: ApprovalCategory::Task,
            details: request_details(&data.extra, ApprovalCategory::Task),
            tool_name,
        };
    }

    match data.kind {
        Some(PermissionRequestKind::Read) => PolicyDecision::Approve,
        Some(PermissionRequestKind::Write) => {
            if !write_paths_are_safe(&data.extra, workspace_root) {
                PolicyDecision::Confirm {
                    category: ApprovalCategory::ExternalWrite,
                    details: request_details(&data.extra, ApprovalCategory::ExternalWrite),
                    tool_name,
                }
            } else if accept_edits {
                PolicyDecision::Approve
            } else {
                PolicyDecision::Confirm {
                    category: ApprovalCategory::Edit,
                    details: request_details(&data.extra, ApprovalCategory::Edit),
                    tool_name,
                }
            }
        }
        Some(PermissionRequestKind::Shell) => PolicyDecision::Confirm {
            category: ApprovalCategory::Shell,
            details: request_details(&data.extra, ApprovalCategory::Shell),
            tool_name,
        },
        Some(PermissionRequestKind::Unknown) | None => {
            match inferred_policy(&tool_name, &data.extra, workspace_root, accept_edits) {
                InferredPolicy::Approve => PolicyDecision::Approve,
                InferredPolicy::Deny => PolicyDecision::Deny(
                    "picopilot does not permit this permission category".to_string(),
                ),
                InferredPolicy::Confirm(ApprovalCategory::Shell) => PolicyDecision::Confirm {
                    category: ApprovalCategory::Shell,
                    details: request_details(&data.extra, ApprovalCategory::Shell),
                    tool_name,
                },
                InferredPolicy::Confirm(ApprovalCategory::Task) => PolicyDecision::Confirm {
                    category: ApprovalCategory::Task,
                    details: request_details(&data.extra, ApprovalCategory::Task),
                    tool_name,
                },
                InferredPolicy::Confirm(
                    category @ (ApprovalCategory::ExternalWrite
                    | ApprovalCategory::Edit
                    | ApprovalCategory::File
                    | ApprovalCategory::Mcp),
                ) => PolicyDecision::Confirm {
                    category,
                    details: request_details(&data.extra, category),
                    tool_name,
                },
            }
        }
        Some(PermissionRequestKind::Mcp) => PolicyDecision::Confirm {
            category: ApprovalCategory::Mcp,
            details: mcp_subject(&data.extra).replace("__", " · "),
            tool_name,
        },
        Some(PermissionRequestKind::Url)
        | Some(PermissionRequestKind::CustomTool)
        | Some(PermissionRequestKind::Memory)
        | Some(PermissionRequestKind::Hook) => {
            PolicyDecision::Deny("picopilot does not permit this permission category".to_string())
        }
        _ => PolicyDecision::Deny("picopilot does not permit this permission category".to_string()),
    }
}

enum InferredPolicy {
    Approve,
    Deny,
    Confirm(ApprovalCategory),
}

fn inferred_policy(
    tool_name: &str,
    extra: &Value,
    workspace_root: &Path,
    accept_edits: bool,
) -> InferredPolicy {
    if is_task_tool(tool_name) {
        return InferredPolicy::Confirm(ApprovalCategory::Task);
    }
    let lower = tool_name.to_ascii_lowercase();
    if matches!(lower.as_str(), "view" | "read" | "grep" | "glob") {
        return InferredPolicy::Approve;
    }
    if matches!(lower.as_str(), "edit" | "create" | "apply_patch") {
        return if !write_paths_are_safe(extra, workspace_root) {
            InferredPolicy::Confirm(ApprovalCategory::ExternalWrite)
        } else if accept_edits {
            InferredPolicy::Approve
        } else {
            InferredPolicy::Confirm(ApprovalCategory::Edit)
        };
    }
    if lower.contains("shell") || lower.contains("bash") || lower.contains("powershell") {
        return InferredPolicy::Confirm(ApprovalCategory::Shell);
    }
    if first_string(extra, &["command", "cmd", "script"]).is_some() {
        return InferredPolicy::Confirm(ApprovalCategory::Shell);
    }
    InferredPolicy::Deny
}

fn is_task_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "task" | "fleet.start" | "task.start" | "subagent" | "sub-agent"
    )
}

fn request_details(extra: &Value, category: ApprovalCategory) -> String {
    let keys = match category {
        ApprovalCategory::Shell => &["fullCommandText", "command", "cmd", "script"][..],
        ApprovalCategory::Task => &["prompt", "description", "task", "agentName"],
        ApprovalCategory::ExternalWrite | ApprovalCategory::Edit | ApprovalCategory::File => {
            &["path", "filePath", "fileName", "file_path", "description"]
        }
        ApprovalCategory::Mcp => &["serverName", "toolName", "toolTitle", "name"],
    };
    first_string(extra, keys).unwrap_or_else(|| "details unavailable".to_string())
}

/// Directories granted with `--add-dir`/`/add-dir`; writes there are treated like project writes.
static EXTRA_ROOTS: std::sync::RwLock<Vec<PathBuf>> = std::sync::RwLock::new(Vec::new());

pub fn add_root(directory: PathBuf) {
    let mut roots = EXTRA_ROOTS.write().expect("extra roots lock poisoned");
    if !roots.contains(&directory) {
        roots.push(directory);
    }
}

pub fn extra_roots() -> Vec<PathBuf> {
    EXTRA_ROOTS
        .read()
        .expect("extra roots lock poisoned")
        .clone()
}

fn write_paths_are_safe(extra: &Value, workspace_root: &Path) -> bool {
    let mut paths = Vec::new();
    collect_keyed_strings(
        extra,
        &[
            "path",
            "filePath",
            "fileName",
            "file_path",
            "possiblePaths",
            "possible_paths",
        ],
        &mut paths,
    );
    !paths.is_empty()
        && paths.iter().all(|path| {
            let path = Path::new(path);
            is_within_workspace(workspace_root, path)
                || extra_roots()
                    .iter()
                    .any(|root| is_within_workspace(root, path))
        })
}

fn is_within_workspace(workspace_root: &Path, path: &Path) -> bool {
    let root = if workspace_root.is_absolute() {
        workspace_root.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(workspace_root)
    };
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let Ok(root) = canonicalize_with_missing_tail(&root) else {
        return false;
    };
    let Ok(candidate) = canonicalize_with_missing_tail(&candidate) else {
        return false;
    };
    let root_key = path_key(&root);
    let candidate_key = path_key(&candidate);
    candidate_key == root_key || candidate_key.starts_with(&(root_key + "/"))
}

fn canonicalize_with_missing_tail(path: &Path) -> std::io::Result<PathBuf> {
    let mut ancestor = path.to_path_buf();
    let mut missing = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            return fs::canonicalize(path);
        };
        missing.push(name.to_os_string());
        if !ancestor.pop() {
            return fs::canonicalize(path);
        }
    }

    let mut resolved = fs::canonicalize(ancestor)?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn path_key(path: &Path) -> String {
    let key = path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    if cfg!(windows) {
        key.to_ascii_lowercase()
    } else {
        key
    }
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    let mut values = Vec::new();
    collect_keyed_strings(value, keys, &mut values);
    values.into_iter().next()
}

fn collect_keyed_strings(value: &Value, keys: &[&str], values: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if keys
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(key))
                {
                    collect_scalar_strings(child, values);
                }
                collect_keyed_strings(child, keys, values);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_keyed_strings(child, keys, values);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn collect_scalar_strings(value: &Value, values: &mut Vec<String>) {
    match value {
        Value::String(value) => values.push(value.clone()),
        Value::Array(array) => {
            for child in array {
                collect_scalar_strings(child, values);
            }
        }
        _ => {}
    }
}

fn safe_session_filename(session_id: &SessionId) -> String {
    session_id
        .to_string()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn default_trust_directory() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".picopilot").join("sessions")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use copilot_sdk::handler::{PermissionHandler, PermissionResult};
    use copilot_sdk::types::{PermissionRequestData, PermissionRequestKind, RequestId, SessionId};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::{
        permission_handler, ApprovalCategory, ApprovalDecision, PermissionGate, TrustStore,
    };

    #[tokio::test]
    async fn auto_approves_read_requests_without_waiting_for_the_ui() {
        let (handler, mut requests) = permission_handler(
            std::env::current_dir().unwrap(),
            false,
            false,
            crate::rules::PermissionRules::default(),
        );
        let request = PermissionRequestData {
            kind: Some(PermissionRequestKind::Read),
            extra: json!({ "path": "src/lib.rs" }),
            ..Default::default()
        };

        let result = handler
            .handle(
                SessionId::from("session-1"),
                RequestId::new("request-1"),
                request,
            )
            .await;

        assert!(matches!(result, PermissionResult::Decision { .. }));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn accept_edits_mode_approves_writes_inside_the_workspace() {
        let workspace = std::env::current_dir().unwrap();
        let (handler, mut requests) = permission_handler(
            workspace.clone(),
            false,
            true,
            crate::rules::PermissionRules::default(),
        );
        let request = PermissionRequestData {
            kind: Some(PermissionRequestKind::Write),
            extra: json!({
                "path": workspace.join("src").join("lib.rs")
            }),
            ..Default::default()
        };

        let result = handler
            .handle(
                SessionId::from("session-write"),
                RequestId::new("request-write"),
                request,
            )
            .await;

        assert!(matches!(result, PermissionResult::Decision { .. }));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn asks_before_workspace_edits_with_a_diff_until_edits_are_trusted() {
        let (handler, mut requests, trust_directory) = test_gate();
        let workspace = std::env::current_dir().unwrap();
        let write = |id: &'static str| {
            let handler = handler.clone();
            let path = workspace.join("src").join("lib.rs");
            tokio::spawn(async move {
                handler
                    .handle(
                        SessionId::from("session-edit"),
                        RequestId::new(id),
                        PermissionRequestData {
                            kind: Some(PermissionRequestKind::Write),
                            extra: json!({ "fileName": path, "diff": "@@ -1 +1 @@\n-a\n+b\n" }),
                            ..Default::default()
                        },
                    )
                    .await
            })
        };
        let first = write("edit-1");
        let request = requests.recv().await.expect("project edit should ask");
        assert_eq!(request.category, ApprovalCategory::Edit);
        assert!(request.category.supports_trust());
        assert!(request.preview.as_deref().unwrap().contains("+b"));
        request.respond_to.send(ApprovalDecision::Trust).unwrap();
        assert!(matches!(
            first.await.unwrap(),
            PermissionResult::Decision { .. }
        ));

        let second = write("edit-2").await.unwrap();
        assert!(matches!(second, PermissionResult::Decision { .. }));
        assert!(
            requests.try_recv().is_err(),
            "trusted edits must not ask again"
        );
        cleanup_trust_directory(trust_directory);
    }

    #[tokio::test]
    async fn confirms_writes_outside_the_workspace_and_through_traversal() {
        let (handler, mut requests, trust_directory) = test_gate();
        // The second case exercises an OS-native absolute path elsewhere on
        // disk; it must be a path this platform's `Path::is_absolute()`
        // actually recognizes as absolute, or it silently degrades into a
        // harmless relative filename joined under the workspace instead.
        #[cfg(windows)]
        let absolute_outside_path = "C:\\outside.txt";
        #[cfg(not(windows))]
        let absolute_outside_path = "/outside.txt";
        for (index, path) in ["../outside.txt", absolute_outside_path]
            .into_iter()
            .enumerate()
        {
            let task = tokio::spawn({
                let handler = handler.clone();
                async move {
                    handler
                        .handle(
                            SessionId::from("session-write"),
                            RequestId::new(format!("request-outside-{index}")),
                            PermissionRequestData {
                                kind: Some(PermissionRequestKind::Write),
                                extra: json!({ "path": path }),
                                ..Default::default()
                            },
                        )
                        .await
                }
            });
            let request = requests.recv().await.expect("outside write should ask");
            assert_eq!(request.category, ApprovalCategory::ExternalWrite);
            assert!(!request.category.supports_trust());
            request
                .respond_to
                .send(ApprovalDecision::ApproveOnce)
                .expect("permission handler should be waiting");
            let result = task.await.expect("permission task should finish");

            assert!(matches!(result, PermissionResult::Decision { .. }));
        }
        assert!(requests.try_recv().is_err());
        assert!(!trust_directory.exists());
        cleanup_trust_directory(trust_directory);
    }

    #[tokio::test]
    async fn rejects_unsupported_permission_categories() {
        let (handler, mut requests) = permission_handler(
            std::env::current_dir().unwrap(),
            false,
            false,
            crate::rules::PermissionRules::default(),
        );
        let result = handler
            .handle(
                SessionId::from("session-url"),
                RequestId::new("request-url"),
                PermissionRequestData {
                    kind: Some(PermissionRequestKind::Url),
                    extra: json!({ "url": "https://example.com" }),
                    ..Default::default()
                },
            )
            .await;

        assert!(matches!(result, PermissionResult::Decision { .. }));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn blocks_shell_and_task_requests_until_the_ui_decides() {
        let (handler, mut requests, trust_directory) = test_gate();

        let shell = confirm_request(
            handler.clone(),
            SessionId::from("session-confirm"),
            PermissionRequestData {
                kind: Some(PermissionRequestKind::Shell),
                extra: json!({ "command": "cargo test" }),
                ..Default::default()
            },
            &mut requests,
            ApprovalDecision::ApproveOnce,
        )
        .await;
        assert!(matches!(shell, PermissionResult::Decision { .. }));

        let task = confirm_request(
            handler,
            SessionId::from("session-confirm"),
            PermissionRequestData {
                kind: Some(PermissionRequestKind::Unknown),
                extra: json!({ "toolName": "task", "prompt": "inspect the code" }),
                ..Default::default()
            },
            &mut requests,
            ApprovalDecision::Deny,
        )
        .await;
        assert!(matches!(task, PermissionResult::Decision { .. }));
        assert!(!trust_directory.exists());
        cleanup_trust_directory(trust_directory);
    }

    #[tokio::test]
    async fn describes_realistic_nested_shell_requests() {
        let (handler, mut requests, trust_directory) = test_gate();
        let task = tokio::spawn(async move {
            handler
                .handle(
                    SessionId::from("session-powershell"),
                    RequestId::new("request-powershell"),
                    PermissionRequestData {
                        kind: Some(PermissionRequestKind::Shell),
                        extra: json!({
                            "permissionRequest": {
                                "kind": "shell",
                                "fullCommandText": "Get-CimInstance Win32_OperatingSystem",
                                "commands": [{
                                    "identifier": "Get-CimInstance",
                                    "readOnly": true
                                }]
                            }
                        }),
                        ..Default::default()
                    },
                )
                .await
        });

        let request = requests.recv().await.expect("shell request should ask");
        assert_eq!(request.tool_name, "Get-CimInstance");
        assert_eq!(request.details, "Get-CimInstance Win32_OperatingSystem");
        request
            .respond_to
            .send(ApprovalDecision::Deny)
            .expect("permission handler should be waiting");
        let _ = task.await.expect("permission task should finish");
        cleanup_trust_directory(trust_directory);
    }

    #[tokio::test]
    async fn persists_task_trust_without_trusting_shell() {
        let (handler, mut requests, trust_directory) = test_gate();
        let task = confirm_request(
            handler,
            SessionId::from("session-trust"),
            PermissionRequestData {
                kind: Some(PermissionRequestKind::Unknown),
                extra: json!({ "toolName": "fleet.start", "prompt": "parallel work" }),
                ..Default::default()
            },
            &mut requests,
            ApprovalDecision::Trust,
        )
        .await;
        assert!(matches!(task, PermissionResult::Decision { .. }));

        let (handler, mut requests) = test_gate_with_directory(trust_directory.clone());
        let trusted_task = handler
            .handle(
                SessionId::from("session-trust"),
                RequestId::new("request-trusted-task"),
                PermissionRequestData {
                    kind: Some(PermissionRequestKind::Unknown),
                    extra: json!({ "toolName": "task", "prompt": "another task" }),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(trusted_task, PermissionResult::Decision { .. }));
        assert!(requests.try_recv().is_err());

        let shell = confirm_request(
            handler,
            SessionId::from("session-trust"),
            PermissionRequestData {
                kind: Some(PermissionRequestKind::Shell),
                extra: json!({ "command": "cargo test" }),
                ..Default::default()
            },
            &mut requests,
            ApprovalDecision::Deny,
        )
        .await;
        assert!(matches!(shell, PermissionResult::Decision { .. }));
        cleanup_trust_directory(trust_directory);
    }

    async fn confirm_request(
        handler: Arc<PermissionGate>,
        session_id: SessionId,
        data: PermissionRequestData,
        requests: &mut mpsc::UnboundedReceiver<super::ApprovalRequest>,
        decision: ApprovalDecision,
    ) -> PermissionResult {
        let task = tokio::spawn(async move {
            handler
                .handle(session_id, RequestId::new("request-confirm"), data)
                .await
        });
        let request = requests
            .recv()
            .await
            .expect("confirmation should reach the UI queue");
        assert!(matches!(
            request.category,
            ApprovalCategory::Shell | ApprovalCategory::Task
        ));
        request
            .respond_to
            .send(decision)
            .expect("permission handler should still be waiting");
        task.await.expect("permission task should finish")
    }

    fn test_gate() -> (
        Arc<PermissionGate>,
        mpsc::UnboundedReceiver<super::ApprovalRequest>,
        PathBuf,
    ) {
        static NEXT_TEST_DIRECTORY: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "picopilot-permissions-{}-{}",
            std::process::id(),
            NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        cleanup_trust_directory(directory.clone());
        let (handler, requests) = test_gate_with_directory(directory.clone());
        (handler, requests, directory)
    }

    fn test_gate_with_directory(
        directory: PathBuf,
    ) -> (
        Arc<PermissionGate>,
        mpsc::UnboundedReceiver<super::ApprovalRequest>,
    ) {
        let (requests, receiver) = mpsc::unbounded_channel();
        let gate = PermissionGate {
            approve_all: false,
            accept_edits: false,
            rules: crate::rules::PermissionRules::default(),
            workspace_root: std::env::current_dir().unwrap(),
            requests,
            trust_store: TrustStore::new(directory),
        };
        (Arc::new(gate), receiver)
    }

    fn cleanup_trust_directory(directory: PathBuf) {
        let _ = fs::remove_dir_all(directory);
    }
}
