# picopilot

A minimalist Rust coding agent built on the GitHub Copilot SDK, with a
Claude Code–style terminal UI and CLI.

```bash
┌───────────────────────────────────────────────────────────────────┐
│ PICOPILOT.EXE                                                     │
│                                                                   │
│ > INITIALIZING SYSTEM... Version: v0.1.0                          │
│ > LOADING NEURAL MODULES... Project: dev                          │
│ > BYPASSING SECURITY... Tools: 17                                 │
│ > ACCESS GRANTED.                                                 │
│                                                                   │
│  ██████╗ ██╗ ██████╗ ██████╗ ██████╗ ██╗██╗      ██████╗ ████████╗│
│  ██╔══██╗██║██╔════╝██╔═══██╗██╔══██╗██║██║     ██╔═══██╗╚══██╔══╝│
│  ██████╔╝██║██║     ██║   ██║██████╔╝██║██║     ██║   ██║   ██║   │
│  ██╔═══╝ ██║██║     ██║   ██║██╔═══╝ ██║██║     ██║   ██║   ██║   │
│  ██║     ██║╚██████╗╚██████╔╝██║     ██║███████╗╚██████╔╝   ██║   │
│  ╚═╝     ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚══════╝ ╚═════╝    ╚═╝   │
└───────────────────────────────────────────────────────────────────┘

────────────────────────────────────────────────────────────────────────────────
❯  
────────────────────────────────────────────────────────────────────────────────
  / for commands
```

## Install

Requires Rust and a GitHub Copilot subscription. The install scripts build a
release binary and install it (`~/.local/bin` on Linux/macOS,
`%LOCALAPPDATA%\Programs\picopilot\bin` on Windows):

```sh
./install.sh --add-to-path      # Linux / macOS
./install.ps1 -AddToPath        # Windows
```

picopilot uses the `copilot` CLI on `PATH` (or `COPILOT_CLI_PATH`) and falls
back to the runtime bundled with the SDK. An installed CLI must be **1.0.117 or
newer**; run `copilot update` if startup reports a version mismatch. The
bundled runtime works, but cannot delegate to custom agents.

On first start, a setup wizard asks which provider to use. Run it again with
`picopilot --configure`.

## Usage

picopilot follows the `claude` CLI. The current directory is the project
unless `--project DIR` is given.

```text
picopilot                         interactive session
picopilot "query"                 interactive session with an initial prompt
picopilot -p "query"              print the answer and exit
cat file | picopilot -p "query"   piped stdin is prepended to the prompt
picopilot -c                      continue the latest conversation here
picopilot -r SESSION_ID "query"   resume a specific conversation
```

| Option | Description |
| --- | --- |
| `-p`, `--print` | Print the final answer and exit (exit code 1 on error) |
| `--output-format text\|json\|stream-json` | Output format with `-p` |
| `-c`, `--continue` | Continue the most recent conversation in this directory |
| `-r`, `--resume ID` | Resume a conversation by session ID |
| `--model MODEL` | Model for this run (overrides the remembered default) |
| `--append-system-prompt TEXT` | Text for the otherwise empty system prompt |
| `--minimal-prompt` | Add a ~100-token system prompt: directory, OS, date, tool guidance |
| `--agents-md` | Add the project's `AGENTS.md` files (or `CLAUDE.md`) to the system prompt |
| `--skills` | Enable every discovered skill from the start, as Copilot does |
| `--permission-mode MODE` | `default`, `acceptEdits`, `plan`, or `bypassPermissions` |
| `--dangerously-skip-permissions` | Same as `--permission-mode bypassPermissions` |
| `--allowedTools RULES...` | Allow without asking, e.g. `Bash(git log:*)`, `Edit`, `Read(./docs/**)` |
| `--disallowedTools RULES...` | Deny matching requests (deny always wins) |
| `--tools LIST` | `default` (shell, view, edit, create), `all`, `""` (none), or names such as `Bash,Read,Edit` |
| `--mcp-config FILE...` | Load MCP servers from Claude-format `{"mcpServers": {...}}` files (always on) |
| `--add-dir DIR...` | Extra directories the agent may access and edit |
| `--project DIR` | Project directory |
| `--configure` | Run the provider setup wizard and exit |

Run `picopilot --help` for the full reference.

### Permissions

Project reads are automatic. Project edits ask first and show the diff
("Yes, allow all edits this session" stops further prompts). Shell commands,
subagents, MCP tools and writes outside the project also ask. In `-p` mode
nothing can ask, so use `--permission-mode acceptEdits`, an allow rule, or
`--dangerously-skip-permissions`.

An interactive session in a folder you have not trusted yet asks
`Trust this folder? [y/N]` first. The answer is shared with the Copilot CLI.

## Claude Code compatibility

picopilot reads Claude Code's settings, in this order (later wins):
`~/.claude/settings.json`, `.claude/settings.json`, `.claude/settings.local.json`.

- **`permissions.allow` / `ask` / `deny`**: Claude rule syntax (`Bash`,
  `Edit`/`Write`, `Read`, `Task`/`Agent`, `mcp__server__tool`). Deny beats ask,
  ask beats allow, and `ask` prompts even in bypass mode.
- **`env`** and **`model`**: applied to the session.
- **`hooks`**: run with Claude's semantics (stdin JSON, matchers, exit code 2
  to block, JSON decisions). Supported events: `PreToolUse`, `PostToolUse`,
  `UserPromptSubmit`, `SessionStart`, `SessionEnd`, `Stop`, `SubagentStop`,
  `Notification`, `PreCompact`. `disableAllHooks` turns them off.
- **MCP servers**: from `~/.claude.json` and the project's `.mcp.json`, off
  until enabled with `/mcp enable NAME`; `--mcp-config` servers are always on.
- **Auto-compaction**: between turns, once fewer than a quarter of the prompt
  budget (at most 16K tokens) is left, or at `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`
  percent. The runtime compacts by itself only past 94%, mid-turn.

## In the session

Type `/` for command completion. Built-in commands run locally. Discovered
skills that are user-invocable also appear, and are sent to the model.

| Command | What it does |
| --- | --- |
| `/status` | Session, model, reasoning level, tools and skills |
| `/context [all]` | Context usage (`all` adds source details) |
| `/model`, `/effort` | Model picker, including reasoning effort |
| `/agent` | Select an agent for this conversation |
| `/clear` | Start a new conversation |
| `/compact [instructions]` | Summarize the conversation to free context |
| `/resume` | Pick a previous conversation |
| `/fleet PROMPT` | Run work through Fleet |
| `/plan` | Toggle plan mode |
| `/add-dir PATH` | Give the agent access to another directory |
| `/init` | Write a `CLAUDE.md` for the project |
| `/mcp [enable\|disable NAME]` | List MCP servers, or turn one on or off |
| `/hooks`, `/permissions` | Show hooks, permission rules |
| `/diff` | Show uncommitted changes |
| `/copy` | Copy the last response to the clipboard |
| `/export [file]` | Save the conversation as Markdown |
| `/login`, `/logout` | Sign in to or out of GitHub Copilot |
| `/help` | List commands and shortcuts |
| `/exit` | Exit (`/quit` also works) |

| Key | Action |
| --- | --- |
| `Enter` / `Shift+Enter` | Send / new line |
| `Up` / `Down` | Recall earlier prompts |
| `Esc` | Interrupt the running turn, close a view |
| `Shift+Tab` | Toggle plan mode |
| `Ctrl+P` | Model picker |
| `Ctrl+K` | Tool picker |
| `Ctrl+S` | Skill picker |
| `Ctrl+N` | New conversation |
| `Ctrl+U` | Context view |
| `Ctrl+O` | Expand details (reasoning, truncated output) |
| `Ctrl+C` | Exit |

`@path` inlines a file or attaches a directory. A line starting with `!` runs a
shell command and adds its output to the conversation.

## Tools, skills and agents

**Tools.** The system prompt is empty and tools are sent as an explicit
allowlist, to keep context small. Every model starts with four tools that
picopilot implements itself in place of Copilot's: the shell, `view`, `edit`
and `create`. Their schemas are one line each (about 600 tokens for all four,
against about 1.6K for Copilot's versions), and their results are capped:
`view` returns 400 lines or 16 KB at a time with a note on how to continue, and
shell output keeps its first 50 and last 150 lines within 8 KB, with the full
output saved to a temporary file. Add Copilot's other tools (`grep`, `glob`,
`apply_patch`, `task`…) with `Ctrl+K` or `--tools`.

**System prompt.** Empty by default. `--minimal-prompt` adds a short one, and
`--agents-md` adds `AGENTS.md` (or `CLAUDE.md`) from the project directory and
its parents. Set them permanently with `minimal_prompt: true` and
`agents_md: true` at the top of `config.yaml`.

**Skills** are discovered from `.agents/skills`, `.github/skills` and
`.claude/skills`, in the project and in your home directory (plus
`~/.copilot/skills` and VS Code's `chat.agentSkillsLocations`). They are off by
default: enable them per conversation with `Ctrl+S`, or by typing `/skill-name`.
To have them all enabled at the start of every conversation, as Copilot does,
use `--skills` or set `skills: true` at the top of `config.yaml`. While any
skill is enabled, the `skill` tool that loads them is added to the tools
automatically, and the model sees each enabled skill's name and description.

**Agents** come from `~/.copilot/agents/`, the project's `.github/agents/`, and
`~/.agents/agents/`. Restart picopilot after adding one. Delegating to custom
agents with `task` needs an installed Copilot CLI.

## Other model providers (experimental)

Besides GitHub Copilot, picopilot can use one or more OpenAI-compatible
endpoints (Ollama, vLLM, LiteLLM, Foundry Local, OpenAI…). Run
`picopilot --configure`, or edit the config file:

- Linux: `~/.config/picopilot/config.yaml`
- macOS: `~/Library/Application Support/picopilot/config.yaml`
- Windows: `%APPDATA%\picopilot\config.yaml`

```yaml
default_provider: ollama
providers:
  ollama:
    base_url: http://localhost:11434/v1
    wire_api: completions   # or: responses
    # api_key: ...
```

Models appear as `<provider>/<model-id>`. Local models must support
OpenAI-style tool calling to edit files or run commands.

**Context window.** picopilot tells the runtime each model's window so that
compaction and `/context` work. Set it for all of a provider's models with
`context_window: 32768` under the provider. For Ollama it is detected: the
context of a loaded model, else the model's `num_ctx`, else Ollama's default of
4096 tokens (or `OLLAMA_CONTEXT_LENGTH` if set where picopilot runs). Ollama
silently cuts prompts longer than that, so raise it on the Ollama server
(`OLLAMA_CONTEXT_LENGTH=32768 ollama serve`) for real work; a startup warning
says when picopilot had to assume the default.

## Development

```sh
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
cargo build --locked
```

The live context-budget test needs a running, signed-in Copilot CLI:

```sh
PICOPILOT_CONTEXT_BUDGET_E2E=1 cargo test --test context_budget -- --ignored --nocapture
```
