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

Supports Linux and macOS on x86-64 and ARM64. The [installer](.github/install.sh) requires Bash and installs to `~/.local/bin`. Open a new terminal or add that directory to your `PATH` if `bart` isn’t found. Upgrade with `bart update`.

<details>
<summary>Build from source and optional Linux dependencies</summary>

- **From source:** `cargo install --locked --git https://github.com/MasterAwesome/bart-harness bart`
- **Clipboard images (`Ctrl+V` on Linux):** requires `wl-paste` or `xclip`
- **Sandbox (`--jail` on Linux):** requires a systemd user session, `systemd-run` and `bubblewrap`

</details>

## First run

[Connect a provider](#providers-and-auth), then run `bart` in your project directory. Bart uses system Python by default and downloads a managed interpreter if needed. To choose an interpreter, use `/settings` → **Python interpreter**.

## Why Bart performs well

- **One persistent Python session instead of isolated tool calls.** Imports, parsed ASTs and JSON, helper functions and open handles persist across cells, letting one turn inspect, transform, edit and test without a separate model round-trip per action.
- **Data stays out of prompt context until needed.** Assigning `text = read(path)` or capturing command output in Python variables lets the agent filter, parse and slice in interpreter memory instead of bloating conversation history with full files or long logs.
- **Non-blocking background jobs with `bg_run`.** Servers, watchers and slow builds run asynchronously via `bg_run(..., notify=regex)` and wake the session on output matches or process exit instead of burning turns polling.
- **Lazy MCP discovery without schema bloat.** Configured MCP tools are queried inside Python via `mcp.find(...)` rather than injecting every server schema into every request.
- **Step-level inspection and reversible turns.** Press **Ctrl+O** to inspect full Python code, stdout/stderr and diffs behind every cell, or use `/rewind` to roll conversation state back to an earlier message.

## Benchmarks

On 62 [FrontierHarness v1.1](https://frontierharness.org) tasks, Bart had the highest pass rate of the four harnesses tested: **72.0%** at an estimated **$0.065 per passed task**. All runs used `gpt-6.1-terra` at medium reasoning effort on the same day. Bart and Codex each ran the suite three times. Pi scored 61.3% with `+codemode` and 58.1% with default settings. Estimated costs include failed attempts at list token prices.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/benchmark-dark.svg">
  <img alt="FrontierHarness v1.1: Bart 72.0%, OpenCode 2.4.2 67.7%, Codex 0.172.0 61.8%, Pi 1.7.0 61.3% with +codemode pass rate. Estimated cost per passed task, including failed attempts: Bart $0.065, OpenCode $0.056, Codex $0.089, Pi $0.041. Same gpt-6.1-terra model at medium reasoning effort." src=".github/assets/benchmark-light.svg">
</picture>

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

The first example adds a provider; the second updates an existing one. Bart stores the command and arguments, not the key. Use a trusted helper that runs non-interactively on the host and prints only the key. Keep secrets out of its arguments.

Use custom headers instead of the provider’s default authentication:

```sh
bart login chat:work --url https://gateway.example/v1 \
  --header 'X-Tenant: finance' \
  --header-command X-Gateway-Token 'op read "op://Work/Gateway Service/token"'
```

Switch models with `/model`, adjust reasoning effort with `/effort` (**Alt+=** / **Alt+-** while typing), and list available `provider/model` pairs with `bart models`. Use `bart models <provider>` for model names and supported effort levels.

## Media

Attach images, recordings, videos and documents with `/attach PATH` or `bart -p "Summarize this" --attach talk.mp3`. In `/settings` → **Model** → **Capabilities**, press Enter to expand, then use ←/→ to choose **auto**, **on** or **off** for the current model and endpoint. You can also filter by name (e.g. `Audio input`). When the catalog is silent, **auto** assumes image input, function calling and text output are available. Audio, video, PDF and document inputs need advertised support or an explicit **on**. Unsupported options stay unavailable. Configure image, audio or video generation separately under **Tools**.

Python uses `read(path)` for both text and media. Generated files are available as `media[N]`.

On supported Responses models, `/effort persistent` enables persistent reasoning. The picker shows it only when advertised. Use `/effort default` to reset.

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
| `!command` | Run a shell command in the working directory and show its output; the model doesn't see it, and it runs without approval or `--jail` isolation |
| `/compact` | Compact context and continue |
| `/settings` | Configure approval mode, sandbox and preferences |

ChatGPT and other Responses API providers use **Function calls** by default. To send Python source directly to a model that supports custom tools, choose **Freeform** under `/settings` → **Tool input**. The choice is saved per provider.

### MCP tools, `AGENTS.md` and skills

```sh
bart mcp add local -- <command> <args...>
bart mcp add remote --url https://example.com/mcp --bearer-token-env MCP_TOKEN
```

Bart calls configured MCP tools directly from Python cells; toggle or inspect servers with `/mcps`. Project conventions load from `AGENTS.md`, and reusable workflows in `~/.agents/skills/<name>/SKILL.md` trigger via `/<name>`.

## Execution control, privacy and license

- **Permissions and isolation:** Bart executes with your user permissions by default (`--approval none`). Pass `--approval manual` to review each cell, `--approval auto` for automated review, or `--jail` (`--no-network`) on Linux to isolate commands with `bubblewrap`.
- **Privacy:** **No telemetry.** Session records are saved locally; `/resume` restores history with a fresh Python interpreter. Prompts are sent only to your selected model provider.
- **License:** [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

## Feedback

Found a bug or have a proposal? [Open an issue](https://github.com/MasterAwesome/bart-harness/issues/new/choose), or report security issues via a [private advisory](https://github.com/MasterAwesome/bart-harness/security/advisories/new).
