English | [한국어](README.ko.md)

# XITA Core

The Rust core of **XITA** — containing the terminal agent (`xita`), the local gateway daemon (`xitad`), and the shared kernel, harness, and workspace crates.

XITA is a **product progress and release management tool** for solo builders and small teams running multiple products. Product tracking, tasks, milestones, releases, decisions, and notes live in **xita desktop** ([xita-app/desktop](https://github.com/xita-app/desktop)), while **xita cli** (`xita`) works alongside it: turn spoken ideas and requests into structured records in the same local workspace, and execute coding tasks directly in your repositories.

Design principles and contributor rules are in [AGENTS.md](AGENTS.md).

## Preview

### xita cli (TUI)
![xita cli TUI](docs/images/xita-cli-tui.png)

### xita web — Portfolio Overview & Product Chat
![xita web overview](docs/images/xita-web-home.png)
![xita web product chat](docs/images/xita-web-chat.png)

## Install

### macOS (Apple Silicon) — App + CLI

```sh
brew tap xita-app/core https://github.com/xita-app/core
brew install --cask xita-app/core/xita    # Xita.app + xita cli + xitad daemon
open -a Xita                              # first launch: registers the background daemon
xita connect                              # connect an LLM provider
```

- **Update**: `xita update` (updates Xita.app, `xita`, and `xitad` together). Use `--check` to check only, or `--beta` / `--stable` to switch update channels.
- **Uninstall**: `brew uninstall --cask xita` (unregisters the daemon; config and sessions stay in `~/.xita`).
- **Manual install**: download `Xita-macos-arm64.zip` from [xita-app/desktop Releases](https://github.com/xita-app/desktop/releases), drag `Xita.app` to `/Applications`, and open it. First launch links `xita` / `xitad` and registers the daemon.

### Linux (arm64 / amd64) & macOS CLI-only

```sh
curl -fsSL https://raw.githubusercontent.com/xita-app/core/main/scripts/install.sh | sh -s -- --beta
xita connect
```

- Installs `xita` and `xitad` to `~/.local/bin` (override with `--prefix <dir>`). Omit `--beta` for stable releases only.
- Options: `--beta`, `--version <tag>`, `--prefix <dir>`, `--from <local-dir>`.
- On Linux, image paste (`Ctrl+V`) uses `wl-clipboard` (Wayland) or `xclip` (X11), and resizes large images with ImageMagick. Start the daemon when needed with `xitad serve`.
- Update with `xita update` or by re-running the install script. Remove with `rm ~/.local/bin/xita ~/.local/bin/xitad`.

## Usage

```sh
xita                                  # interactive chat (TUI on TTY, line mode otherwise)
xita -p <provider> -m <model> -e high # select provider, model (-m accepts provider/model), and effort
xita run "summarize this week's work" # single headless run
xita run --json "..."                 # NDJSON event stream
xita chat "/work <task-id>"           # open chat with an initial message
xita -s <session-id>                  # resume a session
xita web                              # open xita web in your browser
xita sessions [--all]                 # list sessions for this folder (--all for everywhere)
xita models [--remote] [--json]       # list providers, models, and learned effort support
xita efforts [--probe] [--json]       # list effort levels (--probe tests current model)
xita config                           # print merged configuration
```

### Invoking from other apps or scripts

Pass `-m` (model name or `provider/model`) and `-e` (`none|low|medium|high|xhigh|max|ultra`) directly:

```sh
xita -m "$MODEL" -e "$EFFORT"
xita run -m "$MODEL" -e "$EFFORT" "..."
```

Inspect available values programmatically via `xita models --json` and `xita efforts --json`. Effort support is learned dynamically per model from provider responses (cached in `$XITA_HOME/cache/effort.json`).

## TUI

Type `/` to open the command palette with live filtering.

| Command | Description |
| --- | --- |
| `/models [provider/model \| refresh]` | Select model or refresh provider catalog |
| `/connect`, `/disconnect [id]` | Connect or remove a provider |
| `/effort <level \| default \| probe>` | Set reasoning effort (`none` … `ultra`) |
| `/mode [auto \| ask \| plan]` | Switch permission mode (`Shift+Tab`) |
| `/fallback [add\|remove\|set\|clear]` | Configure turn-level fallback model chain |
| `/context-usage`, `/context-window`, `/compact` | Inspect, cap, or compact context |
| `/cost` | Show session token usage and cost |
| `/rewind [turn [all\|chat\|files]]` | Rewind conversation and/or file edits to a turn |
| `/new`, `/fork`, `/sessions [all]`, `/resume [id]`, `/reload`, `/rename <title>` | Session management |
| `/update` | Run `xita update` and reattach to the same session |
| `/work [id]` | Start working on a product work item |
| `/go [auto \| ask]` | Exit `plan` mode and execute the plan |
| `/permissions [clear [kind]]` | View or clear `ask`-mode permanent allowances |
| `/jobs`, `/harness`, `/mcp`, `/memory` | Background jobs, loaded harness, MCP servers, memory |
| `/language [ko \| en]` | Switch UI language |
| `/clear`, `/help`, `/exit` | Clear view, help, exit |

- **Keybindings**: `Enter` send · `Shift+Enter` / `Alt+Enter` / `Ctrl+J` newline · `↑↓` move by line/history · `→` accept next-message suggestion · `Shift+Tab` mode · `Ctrl+V` paste clipboard image · `Ctrl+O` expand/collapse all tool results · `Esc` stop turn · `Ctrl+D` exit. Prefix input with `!` to run a shell command directly and share its output with the next turn.
- **Steer & Queue**: While a turn is streaming, press `Enter` to steer into the next step of the current turn, or `Tab` to queue as the next turn (same in xita web and xita desktop).
- **Interactive Cards**: Approval cards show the exact scope of session/permanent allowances; question cards (`ask_user`) support arrow/number selection, custom text input, and `c` to copy.
- **Inline Graphics**: Renders fenced `mermaid` and `svg` blocks inline on Kitty-graphics terminals (Kitty, Ghostty, WezTerm, etc.), with clean text fallbacks elsewhere.
- **Custom Commands**: Markdown files under `$XITA_HOME/harness/commands/<name>.md` become `/<name>` commands (`$ARGUMENTS` expands trailing input).

## Agent Capabilities

- **Built-in Tools**: `read_file`, `grep`, `glob`, `edit_file`, `write_file`, `shell` (with background jobs), `todo_write`, `ask_user`, `web_fetch`, `web_search`, `agent` (subagents), `memory_*`, `xita_*` workspace tools, and MCP server tools.
- **Permission Modes**:
  - `auto` (default): Full-access execution with confirmation guards only for catastrophic system/home actions (`sudo`, disk wipe/format, shutdown/reboot, `curl | sh`, `launchctl` unload, wiping `/` or `~`, writing to system folders, shell profiles, or `~/Library/LaunchAgents`).
  - `ask`: Confirms file writes, shell commands, and MCP calls (`y` once · `a` this session · `r` always for that scope).
  - `plan`: Read-only planning mode; transition with `/go`.
- **Secret Masking & Exfiltration Guard (`leak`)**: Masks detected secrets in tool results before they reach the model or session logs, blocks outbound tool calls carrying secrets, and confirms potential data exfiltration in every mode including `auto` (loopback and tailnet excluded). Secret file contents and DNS smuggling are asked every time; API calls that carry a token and local uploads are asked only for hosts not seen before, and the card shows what goes where. Allowed hosts are removed with `/permissions`.
- **Safe Edits & Rewind**: Existing files must be read before editing; edits can be rolled back with `/rewind`. Destructive git commands in `auto` mode (`reset --hard`, `clean -f`, `checkout -- .`, `stash drop`, `branch -D`) create an automatic safety snapshot first.
- **Subagents (`agent`)**: Supports `explore` (read-only), `general`, and `research` subagents with `weight` (`light` / `normal` / `heavy`) and adaptive reasoning effort (`[subagent]` in `config.toml`).
- **Project Instructions & Skills**: Loads `AGENTS.md`, `CLAUDE.md`, and `DESIGN.md` from the git root to the working directory (or from immediate child git repos when opened in a non-git wrapper directory), plus project skills from `.agents/skills` and `.claude/skills`.
- **Context Management & Memory**: Large tool outputs are paged to disk (`context_recall` reads slices on demand); context auto-compacts near the model's window; cross-session notes live in `$XITA_HOME/memory/` (`memory_write` / `memory_read`).

### Workspace Recording (`xita_*` tools)

When working inside a registered product repository, `xita` links the session to that product and records updates directly to the shared workspace (`$XITA_WORKSPACE`, default `~/.xita-workspace`):

| Tools | Purpose |
| --- | --- |
| `xita_projects`, `xita_work`, `xita_records` | List products, work board, decisions, insights, releases, capabilities, memos, approvals, documents |
| `xita_work_add`, `xita_work_move`, `xita_work_edit`, `xita_work_start`, `xita_work_finish` | Manage work items, milestones, handoffs, and reviews |
| `xita_decision_*`, `xita_insight_*`, `xita_memo_*` | Record and edit decisions, insights, and inbox memos |
| `xita_release_*`, `xita_capability_*`, `xita_readiness_set`, `xita_product_*` | Plan/complete releases, track capabilities, launch readiness, and product metadata |
| `xita_store_listing*`, `xita_ad_ids_set`, `xita_deploy` | Manage Google Play store listings, AdMob IDs, and builds/uploads |
| `xita_undo` | Undo recorded workspace operations via journal |

## Providers & Configuration

Run `xita connect` (or `/connect` in TUI) to connect a provider. Supported providers include OpenAI, Anthropic, Google Gemini, DeepSeek, xAI, Mistral, Groq, OpenRouter, LiteLLM, Ollama, LM Studio, vLLM, Moonshot, MiniMax, Together AI, Fireworks AI, Cerebras, Z.ai, Alibaba, Claude subscription (`claude-cli`), OpenCode (`opencode-cli`), Gemini subscription (`agy-cli`), and Custom endpoints.

| Wire API (`api`) | Endpoint / Runtime | Notes |
| --- | --- | --- |
| `openai-chat` (default) | `{base}/chat/completions` | Supports `reasoning_content` |
| `openai-responses` | `{base}/responses` | Preserves reasoning items |
| `anthropic-messages` | `{base}/v1/messages` | Thinking blocks & prompt caching (`cache_ttl` 5m/1h) |
| `claude-cli` | `claude -p` | Uses Claude Code subscription login |
| `opencode-cli` | `opencode run` | Uses OpenCode providers |
| `agy-cli` | `agy -p` | Uses Antigravity CLI login |

Configuration layers merge in order: built-in defaults → `$XITA_HOME/config.toml` → `--profile <name>` → `--patch <file>` (`$XITA_HOME` defaults to `~/.xita`).

- API keys are stored in `$XITA_HOME/auth.toml` (`0600`) or referenced via `api_key_env`.
- Harness customizations live under `$XITA_HOME/harness/` (`AGENTS.md`, `CLAUDE.md`, `rules/*.md`, `skills/<name>/SKILL.md`, `hooks.toml`, `policy.toml`, `commands/*.md`).
- MCP servers are configured with `[[mcp]]` entries in `config.toml` (stdio `command` or streamable HTTP `url`).

## Daemon (`xitad`), Portfolio & xita web

`xita` delegates turns and commands to `xitad` when running (use `--local` to run in-process), so `xita cli`, **xita desktop**, and **xita web** share the same sessions, config, and workspace.

```sh
xitad serve     # listens on 127.0.0.1:4317 (+ optional Tailscale 100.64.0.0/10 address)
xitad install   # registers auto-start service (Xita.app uses SMAppService on macOS)
```

- All endpoints except `GET /health` require a Bearer token from `$XITA_HOME/daemon.token`.
- **Portfolio Collection & AI Advice**: Periodically collects git status, Google Play tracks/vitals/reviews, App Store versions/ratings, AdMob revenue, Play sales reports, GitHub issues/PRs/CI, and Linear projects, generating rule-based signals and AI suggestions. See [docs/PORTFOLIO.md](docs/PORTFOLIO.md) for the full HTTP API contract.
- **xita web**: Run `xita web` to open the embedded web UI served at `/app/` (same product management + chat/terminal/explorer/git/browser workspace as xita desktop).
- **AI Usage**: `GET /v1/usage` tracks quota windows across supported connected providers.

## Workspace Structure

| Crate | Role |
| --- | --- |
| `xita-llm` | LLM adapters, message/stream types, `Provider` trait, wire implementations |
| `xita-session` | Append-only session log (`session.vN.jsonl`) and pure message projection |
| `xita-tools` | `Tool` trait and registry |
| `xita-loop` | Turn/step execution loop, hooks, parallel tool dispatch, cancellation |
| `xita-harness` | Config layers, retry, compaction, leak guard, built-in tools, slash commands, `Runner` |
| `xita-domain` | Agent-facing workspace (Markdown + YAML) read/write |
| `xita-ws` | Management-UI workspace operations (ops, conflicts, readiness, handoff) |
| `xita-cli` | `xita` binary (TUI, line mode, headless NDJSON, self-updater) |
| `xita-daemon` | `xitad` HTTP + SSE gateway, portfolio collector, embedded web UI |

## Development

```sh
cargo build
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
scripts/install-macos.sh   # install local build to ~/.local/bin (--uninstall to remove)
```

Releases are built locally via `scripts/release.sh` (beta) or `scripts/release.sh --stable` with `XITA_SIGN_IDENTITY` (and `XITA_NOTARY_PROFILE` when chaining `desktop`). Linux musl builds (`arm64`/`amd64`) run via `scripts/build-linux.sh` in Docker (`XITA_SKIP_LINUX=1` to skip).

## License

[MIT](LICENSE)
