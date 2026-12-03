<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-wordmark-dark.svg">
    <img alt="▚▞ Bart" src=".github/assets/logo-wordmark-light.svg" height="56">
  </picture>
</h1>

<p align="center"><strong>Bart is an agent that likes notebooks!</strong></p>

A terminal coding harness built in Rust around a single persistent Python interpreter. Multi-step file reads, targeted edits, command runs and verification share one live Python session instead of burning extra model turns per tool call, with full **Ctrl+O** inspection of every step.

## Install

```sh
curl -fsSL https://github.com/MasterAwesome/bart-harness/releases/latest/download/install.sh | sh
```

Linux (`x86_64`, `aarch64`) and macOS (Apple Silicon, Intel), requiring **Bash**. Installs to `~/.local/bin` ([inspect install.sh](.github/install.sh)); upgrade in place with `bart update`. If the install directory is missing from `PATH`, the installer adds it to your Bash or Zsh startup files. Open a new terminal to pick up the change, or use `~/.local/bin/bart` immediately. For other shells, add `~/.local/bin` to `PATH` in your shell settings.

### Python interpreter

Choose **/settings → Python interpreter**:

| Mode | Which interpreter runs Bart’s Python cells? |
| --- | --- |
| **System** (default) | Bart tries the first `python3` on `PATH` (outside the project in jail mode). If it runs Python **3.10 or newer**, Bart uses it. If it is missing, unusable, or too old, Bart uses managed Python instead; it does not search for a second `python3`. Before the first fallback download, the TUI explains why and lets you download, choose a custom path, or cancel. Headless runs download without a prompt. |
| **Managed** | Bart skips `PATH` and uses only its pinned [Astral `python-build-standalone`](https://github.com/astral-sh/python-build-standalone) distribution, the same distribution used by `uv`. You do not need to install `uv`. |
| **Custom** | Enter the **absolute path to the Python executable**, e.g. `/usr/bin/python3` or `/home/me/project/.venv/bin/python3`. Bart checks that it runs Python **3.10+** before saving. An invalid entry leaves the previous setting unchanged. Bart then uses that exact executable: you manage it, and there is no automatic fallback if you change or remove it. |

Managed Python downloads on first use. The TUI shows download progress, then installation. Bart verifies the archive before installing it under `$XDG_STATE_HOME/bart/python` (default `~/.local/state/bart/python`). The same pin works offline after installation; when the pin changes, Bart prunes unused older builds after installing the replacement.

The choice persists in `settings.json` as `"python": "system"`, `"python": "managed"`, or `"python": {"custom": "/absolute/path/to/bin/python"}`. Switching modes resets the cell namespace, not your shell’s `PATH`.

<details>
<summary>Build from source and optional Linux dependencies</summary>

- **From source (Rust 1.99+):**
  - From Git: `cargo install --locked --git https://github.com/MasterAwesome/bart-harness bart`
  - From a local checkout: `cargo install --locked --path bart-tui`
- **Clipboard images (`Ctrl+V` on Linux):** requires `wl-paste` or `xclip`
- **Containerless sandbox (`--jail` on Linux):** requires a systemd user session, `systemd-run` and `bubblewrap`

</details>

## First run

[Connect a provider](#providers-and-auth), then open a terminal in the project you want to work on and run `bart`.

## Why Bart performs well

- **One persistent Python session instead of isolated tool calls.** Imports, parsed ASTs and JSON, helper functions and open handles persist across cells, letting one turn inspect, transform, edit and test without a separate model round-trip per action.
- **Data stays out of prompt context until needed.** Assigning `text = read(path)` or capturing command output in Python variables lets the agent filter, parse and slice in interpreter memory instead of bloating conversation history with full files or long logs.
- **Non-blocking background jobs with `bg_run`.** Servers, watchers and slow builds run asynchronously via `bg_run(..., notify=regex)` and wake the session on output matches or process exit instead of burning turns polling.
- **Lazy MCP discovery without schema bloat.** Configured MCP tools are queried inside Python via `mcp.tools(...)` rather than injecting every server schema into every request.
- **Step-level inspection and reversible turns.** Press **Ctrl+O** to inspect full Python code, stdout/stderr and diffs behind every cell, or use `/rewind` to roll conversation state back to an earlier message.

## Benchmarks

Across 62 tasks on [FrontierHarness v1.1](https://frontierharness.org) using the same `gpt-6.1-terra` model at medium reasoning effort (all run same-day), Bart passed **72.0%** of tasks (3×62) at **$0.065** estimated cost per passed task—highest pass rate of the four harnesses tested (vs. **67.7%** OpenCode 2.4.2, **61.8%** Codex 0.172.0 (3×62), and **61.3%** Pi 1.7.0 with `+codemode` / **58.1%** default; estimated cost includes failed attempts at list token prices). Pi (**$0.041**) and OpenCode (**$0.056**) cost less per solved task at lower completion rates, while Bart beat Codex on both pass rate (**+10.2 pp**) and cost per passed task (**≈27% lower** than **$0.089**).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/benchmark-dark.svg">
  <img alt="FrontierHarness v1.1: Bart 72.0%, OpenCode 67.7%, Codex 61.8%, Pi 61.3% pass rate. Estimated cost per passed task, including failed attempts: Bart $0.065, OpenCode $0.056, Codex $0.089, Pi $0.041. Same gpt-6.1-terra model at medium reasoning effort." src=".github/assets/benchmark-light.svg">
</picture>

<sub>Tested across several Claude and other GPT models in interactive use but benchmarks are expensive, would love contributions here!</sub>

## Providers and auth

Use an existing **ChatGPT** or **Claude Code** subscription, an API provider, or a local model server:

```sh
bart login chatgpt            # ChatGPT subscription (--device for headless code login)
```

For Claude Code, install `claude` and run `claude auth login`; Bart discovers it automatically in `/model`.

For API and local endpoints, specify `<protocol>:<name>` and pipe the key on stdin (or pass `--no-key`):

```sh
bart login responses:openai   --url https://api.openai.com/v1 < key-file
bart login messages:anthropic --url https://api.anthropic.com/v1 < key-file
bart login gemini:gemini      --url https://generativelanguage.googleapis.com/v1beta < key-file
bart login chat:openrouter    --url https://openrouter.ai/api/v1 < key-file
bart login chat:local         --url http://localhost:8080/v1 --no-key
```

To use a password manager or another key helper instead of storing the API key in Bart, pass `--key-command` and put the program and its arguments after `--`:

```sh
bart login responses:openai --url https://api.openai.com/v1 --key-command -- op read op://Private/OpenAI/credential
bart login openai --key-command -- secret-tool lookup service openai
```

The first example adds a provider; the second switches an existing provider to a key command. At login Bart checks that the command prints one printable ASCII token, then saves the command, its arguments, and the provider URL, not the output. Bart will not use the command for a different URL. Do not put secrets in the arguments. Bart runs the command again when it first needs the key and retries once with a fresh key on HTTP 401 if the provider configuration and key command still match.

The command runs on the host with your environment, no stdin or terminal, and your home directory as its working directory (or `/` if unset). It has 30 seconds to finish. Bart passes arguments literally, without shell interpolation. Use a trusted executable and arguments; give scripts a shebang to select their interpreter, since Unix may run executable text files without one through a shell. Unlock your password manager first if it requires an interactive login. Bart kills the helper’s process group on timeout, cancellation, or oversized output, not after normal exit. A helper that leaves background processes with closed standard streams can leave them running.

Switch models with `/model`, adjust reasoning effort with `/effort` (**Alt+=** / **Alt+-** while typing), and list available `provider/model` pairs with `bart models`. Use `bart models <provider>` for model names and supported effort levels.

## CLI and scripting

```sh
bart -p "Summarize the errors in these logs and write summary.md"
bart --json
bart --resume
bart --approval manual --jail --no-network
```

- `-p, --prompt <TEXT>` runs headless for CI or scripts (`--keep-background-jobs` leaves spawned processes running after completion).
- `--json` streams a session over JSON lines (`messages` on stdin, `events` on stdout).
- `--resume` / `--session <ID>` continue saved local sessions; `--temporary` discards history on exit.
- Run `bart --help` for the full option list.

## Interactive controls and customization

| Key or command | Action |
| --- | --- |
| `Enter` | Send prompt, or steer an active turn |
| `Tab` | Queue a message for the next turn |
| `Esc` | Interrupt the current turn |
| `Ctrl+O` | Inspect full code, stdout/stderr and diffs per cell |
| `Alt+Enter` / `Ctrl+J` | Insert newline |
| `@` | Insert a workspace file path |
| `Ctrl+V` | Paste a clipboard screenshot |
| `/resume`, `/rewind` | Resume a session; undo conversation back to an earlier message (files untouched) |
| `/compact` | Compact context and continue |
| `/settings` | Configure approval mode, sandbox and preferences |

For a Responses API provider, `/settings` → **Tool input** defaults to **Freeform** for tools that support it (currently Python). Choose **Function calls** if the endpoint or model rejects custom tools. The choice is saved per provider.

### MCP tools, `AGENTS.md` and skills

```sh
bart mcp add local -- <command> <args...>
bart mcp add remote --url https://example.com/mcp --bearer-token-env MCP_TOKEN
```

Bart calls configured MCP tools directly from Python cells; toggle or inspect servers with `/mcps`. Project conventions load from `AGENTS.md`, and reusable workflows in `~/.agents/skills/<name>/SKILL.md` trigger via `/<name>`.

## Execution control, privacy and license

- **Permissions and isolation:** Bart executes with your user permissions by default (`--approval none`). Pass `--approval manual` to review each cell, `--approval auto` for automated review, or `--jail` (`--no-network`) on Linux to isolate commands with `bubblewrap`.
- **Privacy:** **No telemetry.** Session records are saved locally; `/resume` restores history with a fresh Python interpreter. Prompts are sent only to your selected model provider.
- **Safety and license:** Built in Rust (`unsafe_code = "forbid"`), licensed under **MIT** or **Apache-2.0**.

## Feedback

Found a bug or have a proposal? [Open an issue](https://github.com/MasterAwesome/bart-harness/issues/new/choose), or report security issues via a [private advisory](https://github.com/MasterAwesome/bart-harness/security/advisories/new).
