<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-wordmark-dark.svg">
    <img alt="Bart — Terminal AI Coding Agent" src=".github/assets/logo-wordmark-light.svg" height="56">
  </picture>
</h1>

Bart is an open-source AI coding agent for the terminal, written in Rust. Its single tool is a persistent Python session, where agents can combine shell commands, file edits and data analysis without losing state between turns.

For larger tasks, Bart supports model-agnostic swarms that work in parallel and coordinate through a shared message board.

Bart led a [four-harness comparison](#benchmarks) on [FrontierHarness v1.1](https://frontierharness.org) with a **64.0%** pass rate and the lowest cost per passed task (**$0.041**).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/swarm-dark.png">
  <img alt="Seven agents coordinating FPGA timing closure on Bart’s message board. The pipelined design meets timing on all ten placement seeds." src=".github/assets/swarm-light.png" width="100%">
</picture>

## Install

```sh
curl -fsSL https://github.com/MasterAwesome/bart-harness/releases/latest/download/install.sh | sh
```

Bart supports Linux and macOS on x86_64 and ARM64. [Prebuilt binaries and SHA-256 checksums](https://github.com/MasterAwesome/bart-harness/releases) are available on GitHub Releases.

## Provider setup

Use your ChatGPT account, Claude Code login, API key or local OpenAI-compatible server.

| Provider | Command |
| --- | --- |
| ChatGPT | `bart login chatgpt` |
| Claude Code | `claude auth login` |
| OpenAI API | `bart login responses:openai --url https://api.openai.com/v1 < key-file` |
| Anthropic API | `bart login messages:anthropic --url https://api.anthropic.com/v1 < key-file` |
| Gemini API | `bart login gemini:gemini --url https://generativelanguage.googleapis.com/v1beta < key-file` |
| OpenRouter | `bart login chat:openrouter --url https://openrouter.ai/api/v1 < key-file` |
| Local server | `bart login chat:local --url http://localhost:8080/v1 --no-key` |

`bart login` reads API keys from standard input. You can pipe in a key instead of using `< key-file`.

Run `bart` in your project directory and select a model. By default, Bart runs code without sandboxing or approval prompts; configure them in `/settings` or see `bart --help`.

## Swarms and the message board

Start a swarm with `/swarm <task>`. The main agent sets the objective, assigns work and verifies the result. Agents share project files but have separate conversations and Python sessions. Each agent can use a different provider, model and reasoning effort.

The message board groups findings and pinned decisions by topic. Agents can assign tasks to one another or to a topic. The next available agent covering that topic picks up the task.

Use `/agents` or `Ctrl+S` to open the agents view, where you can follow the board or read an agent’s transcript.

## Usage

| Key | Main session |
| --- | --- |
| `Enter` | Send a prompt or steer the active turn |
| `Tab` | Queue a follow-up for the next turn |
| `Esc` | Interrupt the active turn |
| `Alt+Enter` or `Ctrl+J` | Insert a newline |
| `@` | Complete a workspace file path |
| `Ctrl+V` | Paste an image from the clipboard |
| `Ctrl+O` | Inspect code, command output and diffs |
| `Ctrl+F` | Search the transcript |
| `Ctrl+S` | Toggle the agents view |
| `Alt+=` or `Alt+-` | Increase or decrease reasoning effort |

On the **message board**, use `↑` and `↓` to select a topic or agent, `Tab` to switch between the list and reading pane, `/` to filter messages and `End` to follow live updates.

## Benchmarks

Bart 0.1.4 led all four harnesses on both pass rate and cost, passing **64.0%** of trials (119/186) at an estimated **$0.041 per passed task**. Next were Codex 0.180.0 (57.5%, $0.087), Pi 1.12.0 with `+codemode` (56.5%, $0.049) and OpenCode 2.7.0 (54.3%, $0.063).

All four harnesses ran 3 interleaved sweeps of the same 62 [FrontierHarness v1.1](https://frontierharness.org) tasks (744 trials total) on the same day with `gpt-6.1-terra` at medium reasoning effort. Cost estimates apply common list token prices to recorded usage and include failed attempts.

Three tasks require background services to outlive agent exit; Codex and OpenCode tear down child processes on shutdown, and Pi hit a CLI-parsing failure on one task prompt. Even if those harnesses are credited with perfect scores on every affected trial (Codex 62.4%, OpenCode 59.1%, Pi 58.1%)—or those tasks are excluded—Bart still leads on both pass rate and cost per passed task (under half Codex’s spend).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/benchmark-dark.svg">
  <img alt="FrontierHarness v1.1 pass rates and estimated costs per passed task. Bart had both the highest pass rate and the lowest cost." src=".github/assets/benchmark-light.svg">
</picture>

[Issues](https://github.com/MasterAwesome/bart-harness/issues/new/choose) · [Security](https://github.com/MasterAwesome/bart-harness/security/advisories/new) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
