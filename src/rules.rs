//! Claude-style permission rules: `Tool` or `Tool(specifier)`, from `--allowedTools`,
//! `--disallowedTools`, and `permissions.allow`/`ask`/`deny` in `.claude/settings*.json`.
//! Deny wins over ask, ask over allow; anything unmatched falls through to picopilot's policy.

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolFamily {
    Bash,
    Edit,
    Read,
    Task,
    /// MCP tools; the subject is `server__tool`, as in Claude's `mcp__server__tool` rules.
    Mcp,
}

impl ToolFamily {
    /// Maps Claude and Copilot tool names onto the families rules can name.
    pub fn of(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "bash" | "shell" | "powershell" => Self::Bash,
            "edit" | "write" | "multiedit" | "create" | "apply_patch" | "notebookedit" => {
                Self::Edit
            }
            "read" | "view" | "grep" | "glob" => Self::Read,
            "task" | "agent" => Self::Task,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    family: ToolFamily,
    specifier: Option<String>,
}

impl Rule {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix("mcp__") {
            let specifier = if rest.contains("__") {
                rest.to_string()
            } else {
                format!("{rest}__*")
            };
            return Some(Self {
                family: ToolFamily::Mcp,
                specifier: Some(specifier),
            });
        }
        let (name, specifier) = match text.split_once('(') {
            Some((name, rest)) => (name, Some(rest.strip_suffix(')')?.trim().to_string())),
            None => (text, None),
        };
        Some(Self {
            family: ToolFamily::of(name.trim())?,
            specifier: specifier.filter(|specifier| !specifier.is_empty() && specifier != "*"),
        })
    }

    fn matches(&self, family: ToolFamily, subject: &str) -> bool {
        if self.family != family {
            return false;
        }
        let Some(specifier) = &self.specifier else {
            return true;
        };
        match specifier.strip_suffix(":*") {
            Some(prefix) => subject == prefix || subject.starts_with(&format!("{prefix} ")),
            None => wildcard(specifier.trim_start_matches("./"), subject),
        }
    }
}

/// `*` matches any run of characters (including `/`, so `**` works too).
pub(crate) fn wildcard(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    if parts.is_empty() {
        return rest.is_empty();
    }
    for (index, part) in parts.iter().enumerate() {
        if index == parts.len() - 1 {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(found) => rest = &rest[found + part.len()..],
            None => return false,
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleDecision {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionRules {
    allow: Vec<Rule>,
    ask: Vec<Rule>,
    deny: Vec<Rule>,
    /// Rule texts as written, for `/permissions`.
    texts: Vec<(RuleDecision, String)>,
}

impl PermissionRules {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.ask.is_empty() && self.deny.is_empty()
    }

    pub fn add(&mut self, decision: RuleDecision, texts: impl IntoIterator<Item = String>) {
        let texts: Vec<String> = texts.into_iter().collect();
        let target = match decision {
            RuleDecision::Allow => &mut self.allow,
            RuleDecision::Ask => &mut self.ask,
            RuleDecision::Deny => &mut self.deny,
        };
        for text in texts {
            if let Some(rule) = Rule::parse(&text) {
                target.push(rule);
                self.texts.push((decision, text));
            }
        }
    }

    /// Loads `permissions` from `~/.claude/settings.json`, then the project's
    /// `.claude/settings.json` and `.claude/settings.local.json`.
    pub fn load_settings(project: &Path, home: Option<&Path>) -> Self {
        let mut rules = Self::default();
        for settings in crate::settings::load(project, home) {
            for (key, decision) in [
                ("allow", RuleDecision::Allow),
                ("ask", RuleDecision::Ask),
                ("deny", RuleDecision::Deny),
            ] {
                let texts = settings["permissions"][key]
                    .as_array()
                    .into_iter()
                    .flatten();
                rules.add(
                    decision,
                    texts.filter_map(|v| v.as_str().map(str::to_string)),
                );
            }
        }
        rules
    }

    /// One line per rule, deny first, as `/permissions` shows them.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (decision, label) in [
            (RuleDecision::Deny, "deny"),
            (RuleDecision::Ask, "ask"),
            (RuleDecision::Allow, "allow"),
        ] {
            for (_, text) in self.texts.iter().filter(|(d, _)| *d == decision) {
                lines.push(format!("{label:<5} {text}"));
            }
        }
        lines
    }

    pub fn decide(&self, family: ToolFamily, subject: &str) -> Option<RuleDecision> {
        if self.deny.iter().any(|rule| rule.matches(family, subject)) {
            Some(RuleDecision::Deny)
        } else if self.ask.iter().any(|rule| rule.matches(family, subject)) {
            Some(RuleDecision::Ask)
        } else if self.allow.iter().any(|rule| rule.matches(family, subject)) {
            Some(RuleDecision::Allow)
        } else {
            None
        }
    }
}

/// Splits CLI rule lists on commas/spaces outside parentheses: `"Bash(git log:*),Edit"`.
pub fn split_rule_list(values: &[String]) -> Vec<String> {
    let mut rules = Vec::new();
    for value in values {
        let (mut current, mut depth) = (String::new(), 0usize);
        for character in value.chars() {
            match character {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' | ' ' if depth == 0 => {
                    rules.extend((!current.is_empty()).then(|| std::mem::take(&mut current)));
                    continue;
                }
                _ => {}
            }
            current.push(character);
        }
        rules.extend((!current.is_empty()).then_some(current));
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(allow: &[&str], deny: &[&str]) -> PermissionRules {
        let mut rules = PermissionRules::default();
        rules.add(RuleDecision::Allow, allow.iter().map(|s| s.to_string()));
        rules.add(RuleDecision::Deny, deny.iter().map(|s| s.to_string()));
        rules
    }

    #[test]
    fn matches_claude_rule_syntax() {
        let rules = rules(
            &["Bash(git log:*)", "Bash(npm run test *)", "Edit"],
            &["Bash(git push:*)"],
        );
        assert_eq!(
            rules.decide(ToolFamily::Bash, "git log -1"),
            Some(RuleDecision::Allow)
        );
        assert_eq!(rules.decide(ToolFamily::Bash, "git logx"), None);
        assert_eq!(
            rules.decide(ToolFamily::Bash, "npm run test unit"),
            Some(RuleDecision::Allow)
        );
        assert_eq!(
            rules.decide(ToolFamily::Bash, "git push origin"),
            Some(RuleDecision::Deny)
        );
        assert_eq!(
            rules.decide(ToolFamily::Edit, "/tmp/x"),
            Some(RuleDecision::Allow)
        );
        assert_eq!(rules.decide(ToolFamily::Task, "x"), None);
        let mcp = super::tests::rules(&["mcp__echo"], &["mcp__web__fetch"]);
        assert_eq!(
            mcp.decide(ToolFamily::Mcp, "echo__secret"),
            Some(RuleDecision::Allow)
        );
        assert_eq!(
            mcp.decide(ToolFamily::Mcp, "web__fetch"),
            Some(RuleDecision::Deny)
        );
        assert_eq!(mcp.decide(ToolFamily::Mcp, "web__search"), None);
    }

    #[test]
    fn deny_wins_and_paths_glob() {
        let rules = rules(&["Bash"], &["Bash(rm *)", "Read(./.env)", "Edit(/etc/**)"]);
        assert_eq!(
            rules.decide(ToolFamily::Bash, "rm -rf x"),
            Some(RuleDecision::Deny)
        );
        assert_eq!(
            rules.decide(ToolFamily::Bash, "ls"),
            Some(RuleDecision::Allow)
        );
        assert_eq!(
            rules.decide(ToolFamily::Read, ".env"),
            Some(RuleDecision::Deny)
        );
        assert_eq!(
            rules.decide(ToolFamily::Edit, "/etc/hosts"),
            Some(RuleDecision::Deny)
        );
    }

    #[test]
    fn splits_cli_lists_outside_parentheses() {
        assert_eq!(
            split_rule_list(&["Bash(git log:*),Edit Read".into(), "Task".into()]),
            ["Bash(git log:*)", "Edit", "Read", "Task"]
        );
    }

    #[test]
    fn loads_settings_files() {
        let dir = std::env::temp_dir().join(format!("pp-rules-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(
            dir.join(".claude/settings.local.json"),
            r#"{"permissions":{"allow":["Bash(cargo test:*)","Bash"],"ask":["Bash(git push:*)"],"deny":["Read(secret.txt)"]}}"#,
        )
        .unwrap();
        let rules = PermissionRules::load_settings(&dir, None);
        assert_eq!(
            rules.decide(ToolFamily::Bash, "cargo test"),
            Some(RuleDecision::Allow)
        );
        assert_eq!(
            rules.decide(ToolFamily::Read, "secret.txt"),
            Some(RuleDecision::Deny)
        );
        assert_eq!(
            rules.decide(ToolFamily::Bash, "git push"),
            Some(RuleDecision::Ask)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
