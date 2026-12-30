# Vali

[![License: MIT](https://img.shields.io/badge/license-MIT-green)](https://github.com/alytaphoenix/vali/blob/main/LICENSE)

Vali is a keyboard-first [Ratatui](https://ratatui.rs) command center for durable local bots. It is the TUI companion to [Forseti](https://github.com/alytaphoenix/forseti) — create, configure, schedule, and monitor local AI agent bots from your terminal.

## What it does

- **Bot management** — create, edit, and delete bot configurations with persistent storage (TOML + redb).
- **Multiple runtimes** — drive bots through Pi, OpenCode, Omp, Vibe, custom commands, ACP (Agent Client Protocol), or Forseti workflows.
- **Permission modes** — `ReadOnly`, `Edit`, or `FullAccess` per bot, with per-run elevation and refusal handling.
- **Scheduled automations** — cron-based recurring prompts per bot, with catch-up on startup.
- **Webhook listener** — loopback-only HTTP listener (`127.0.0.1:8788`) for inbound triggers, plus outbound webhook delivery.
- **Forseti integration** — import, scaffold, and run Forseti workflows; resolve approval gates and review items directly from the TUI.
- **SOUL.md / MEMORY.md** — per-bot identity and memory files, editable in-app with AI-assisted memory compaction.
- **MCP servers** — attach generic MCP servers to any bot.
- **Live dashboard** — three-column Ratatui UI: bot list, home chat transcript, and status rail with active runs, approvals, and scheduling.

## Runtimes

| Runtime    | Description                                      |
|------------|--------------------------------------------------|
| `pi`       | [Pi](https://github.com/alytaphoenix/pi) agent  |
| `opencode` | [OpenCode](https://opencode.ai) agent            |
| `omp`      | Omp agent                                        |
| `vibe`     | [Mistral Vibe](https://github.com/mistralai/vibe) |
| `custom`   | Arbitrary shell command                          |
| `forseti`  | [Forseti](https://github.com/alytaphoenix/forseti) workflow runtime |
| `acp`      | Agent Client Protocol server                     |

## Install

### Prerequisites

- Rust 1.96.1 or later (edition 2024)
- [Forseti](https://github.com/alytaphoenix/forseti) — pulled automatically as a git dependency

### Build from source

```sh
git clone https://github.com/alytaphoenix/vali.git
cd vali
cargo build --release
./target/release/vali
```

### Cargo

```sh
cargo install --git https://github.com/alytaphoenix/vali
```

## Usage

Run `vali` with no arguments to start the TUI:

```sh
vali
```

### Keybindings

| Key | Action              |
|-----|---------------------|
| `n` | New bot wizard      |
| `t` | Test run            |
| `r` | Run bot             |
| `s` | Stop bot            |
| `e` | Edit bot            |
| `a` | Approvals           |
| `R` | Runs view           |
| `?` | Help                |
| `q` | Quit                |

### Subcommands

Vali also exposes headless subcommands for scripting and MCP integration:

```sh
vali forseti-mcp    # Forseti MCP server mode
vali webhook-mcp    # Webhook MCP server mode
vali webhook-send   # Send an outbound webhook
vali acp            # ACP server mode
```

## Configuration

Vali stores its data in `~/.local/share/vali/` (macOS/Linux) or `%APPDATA%/vali/` (Windows). Override with the `VALI_HOME` environment variable.

- `settings.toml` — global settings (Forseti database path, webhook host/port)
- `bots/<slug>/bot.toml` — per-bot configuration
- `bots/<slug>/SOUL.md` — bot identity/personality
- `bots/<slug>/MEMORY.md` — bot persistent memory
- `bots/<slug>/workflows/` — Forseti workflow files

The Forseti database is shared with the Forseti GUI (default: `~/.local/share/forseti/forseti.redb`), so runs started from Vali appear in Forseti and vice versa.

## Relationship to Forseti

[Vali](https://github.com/alytaphoenix/vali) and [Forseti](https://github.com/alytaphoenix/forseti) are companion projects:

- **Forseti** is the workflow designer, enforcement runtime, and audit viewer (iced GUI).
- **Vali** is the keyboard-first terminal command center for creating and managing the bots that run inside those workflows.

They share a redb database, so runs, approvals, and audit history are visible from both tools.

## License

MIT — see [LICENSE](LICENSE).
