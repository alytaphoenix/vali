# Vali

[![License: MIT](https://img.shields.io/badge/license-MIT-green)](https://github.com/alytaphoenix/vali/blob/main/LICENSE)

![vali header](.github/header.gif)

Vali is a keyboard-first Ratatui command center for durable local bots. The TUI is the bot designer, chat console, run monitor, approval surface, and scheduling cockpit. Bots persist as TOML configurations with SOUL.md and MEMORY.md files; runs execute through one of seven runtime adapters and store results in a shared redb database.

Vali governs bot lifecycle and run orchestration. It does not sandbox the agent runtimes it spawns — each runtime process inherits the executing Vali process's permissions. Permission modes (`ReadOnly`, `Edit`, `FullAccess`) are advisory postures passed to the runtime, not enforced sandboxes.

## What it does

- Durable bot workspaces on disk: `bots/<slug>/{bot.toml,SOUL.md,MEMORY.md,skills/,workflows/,sessions/,runs/}` with `0700` directories and `0600` files.
- Seven runtime adapters: Pi, OpenCode, Omp, Vibe, Custom (shell command), Forseti (embedded workflow), and ACP (Agent Client Protocol).
- Per-bot FIFO run queue (max 64 queued) with a 30-minute default timeout and restart recovery.
- Three permission postures — `ReadOnly`, `Edit`, `FullAccess` — with per-run elevation and refusal dismissal.
- Cron-scheduled automations per bot with startup catch-up; paused schedules advance `next_run_at` without backfilling.
- Loopback-only webhook listener (`127.0.0.1:8788`) for inbound triggers with bearer-token auth; outbound webhook delivery with HMAC signing.
- Embedded Forseti runtime: scaffold, import, and run `.forseti.json` workflows; resolve approval gates and review items from the TUI.
- SOUL.md and MEMORY.md editing in-app, with AI-assisted memory compaction via a fresh ReadOnly session.
- Generic MCP server attachment per bot; marked OpenCode plugin directories managed on workspace change.
- Headless subcommands: `forseti-mcp`, `webhook-mcp`, `webhook-send`, and `acp` for scripting and MCP/ACP integration.

## Bot model

A bot is a durable workspace configuration stored as TOML at `bots/<slug>/bot.toml`. Each bot has a stable UUID, a human-readable name (unique case-insensitively), a directory-safe slug, a workspace path, a runtime configuration, scheduled automations, and webhook settings. Configurations never contain expanded secret values.

The runtime configuration selects one of seven kinds. `Custom` requires a shell command; `Forseti` requires a workflow path and driver; the rest are self-contained adapters. Permission mode is set per bot and can be elevated for a single retry without persisting the change.

SOUL.md defines the bot's identity and behavioral constraints. MEMORY.md holds persistent notes across sessions. Both are editable in the TUI editor alongside the bot configuration. Memory compaction spawns a fresh ReadOnly run that proposes a condensed MEMORY.md; the proposal is written only after explicit confirmation.

## Runtime adapters

Each runtime kind maps to a dedicated adapter in `src/runtime/`:

- **Pi** — spawns the `pi` CLI agent with prompt passed via stdin.
- **OpenCode** — drives `opencode` with per-run MCP server registration; manages marked plugin directories in the workspace.
- **Omp** — drives the `omp` agent CLI.
- **Vibe** — drives Mistral Vibe with session persistence.
- **Custom** — executes an arbitrary shell command with the prompt as input.
- **Forseti** — embeds the Forseti workflow runtime in-process; scaffolds new workflows, imports existing `.forseti.json` files, and surfaces approval gates and review items as NeedsYou items in the TUI.
- **Acp** — exposes the bot as an ACP (Agent Client Protocol) server over stdio, allowing Forseti or another Vali bot to drive it via `session/new`, `session/prompt`, and `session/cancel`.

The Forseti adapter can itself drive external agents through `DriverKind` (Embedded, Pi, OpenCode, Omp, Vibe, Custom), making Vali a meta-orchestrator: a Forseti workflow running inside Vali can delegate to any of the other six runtime kinds.

## Scheduling

Automations are cron expressions attached to a bot. Vali accepts standard five-field expressions and the six/seven-field forms supported by the `cron` crate. All evaluation happens in `chrono::Local`. Overdue schedules catch up once at startup; paused or disabled automations still advance `next_run_at` without backfilling missed runs. The scheduler ticks every 250 ms.

## Webhooks

The webhook listener binds to `127.0.0.1:8788` by default (distinct from Forseti's 8787). Inbound webhooks require a bearer token; tokens are stored as SHA-256 digests and never logged. Inbound triggers enqueue a run with the request body as the prompt. Outbound webhooks deliver run results to configured URLs with HMAC-SHA256 signatures.

The `webhook-mcp` subcommand exposes webhook management as an MCP server over stdio. The `webhook-send` subcommand sends a one-off outbound webhook from the command line.

## Relationship to Forseti

Vali and [Forseti](https://github.com/alytaphoenix/forseti) are companion projects sharing a redb database:

- **Forseti** is the workflow designer, enforcement runtime, and audit viewer (iced GUI). It governs tool side effects routed through its broker.
- **Vali** is the keyboard-first terminal command center for creating and managing the bots that run inside those workflows. It does not govern or sandbox the agent runtimes it spawns.

Runs started from Vali appear in Forseti's Activity view and vice versa. The shared database defaults to the platform data directory (e.g. `~/Library/Application Support/Forseti/forseti.redb` on macOS). Vali's own data root defaults to the platform data directory for "Vali" and can be overridden with `VALI_HOME`.

## Quick start

Requires Rust 1.96.1 or newer and `git` on `PATH`.

```sh
git clone https://github.com/alytaphoenix/vali.git
cd vali
cargo run --release
```

The TUI opens on the dashboard. Press `n` to create a bot, `?` for keybindings, `q` to quit.

### Keybindings

| Key | Action          |
|-----|-----------------|
| `n` | New bot wizard  |
| `t` | Test run        |
| `r` | Run bot         |
| `s` | Stop bot        |
| `e` | Edit bot        |
| `a` | Approvals       |
| `R` | Runs view       |
| `?` | Help            |
| `q` | Quit            |

### Headless subcommands

```sh
vali forseti-mcp --database <PATH> --run-id <UUID> --agent-id <ID>
vali webhook-mcp
vali webhook-send <url> <payload>
vali acp
```

Each subcommand dispatches before any terminal setup and never writes to stdout outside its protocol transport.

## Persistence and recovery

Bot configurations, runs, events, and sessions are stored on disk under the data root. Directories are `0700`, files `0600`, written via an atomic writer. Bot creation is staged in a sibling temp directory then renamed so conflicts never leave partial state. Corrupt `bot.toml` files are surfaced as errors and never overwritten. Deletion removes only Vali-managed state and marked OpenCode plugin directories.

The Forseti database is shared via redb. A run lease prevents the Vali TUI and Forseti GUI from advancing the same workflow simultaneously. Active runs are reconciled into the UI every 500 ms.

## Development

```sh
cargo fmt -- --check
cargo test
cargo check --all-targets
```

The test suite covers bot store CRUD and corruption handling, runtime adapter contracts, scheduler catch-up and pause semantics, webhook auth and validation, ACP protocol handling, Forseti runtime integration, and UI rendering.

Key modules:

- `src/bot.rs` — bot configuration types, validation rules, runtime/permission enums
- `src/store.rs` — `BotStore`: durable bot workspaces, runs, events, sessions on disk
- `src/app.rs` — application state, action reducer, effect dispatch
- `src/runtime/mod.rs` — run engine contracts, `RunManager` FIFO queue, runtime registry
- `src/runtime/forseti.rs` — embedded Forseti runtime: pump, scaffolds, gate resolution
- `src/runtime/{pi,opencode,omp,vibe,custom,acp,process}.rs` — individual runtime adapters
- `src/scheduler.rs` — cron parsing, startup catch-up, tick loop
- `src/webhook.rs` — inbound listener, bearer tokens, outbound sender, MCP tools
- `src/acp.rs` — ACP server over stdio
- `src/forseti_mcp.rs` — embedded Forseti MCP broker server
- `src/ui/` — pure Ratatui renderers: dashboard, editor, runs, approvals, widgets
- `src/config.rs` — settings loading/saving, data root resolution
- `src/atomic.rs` — atomic file writer with `0600` permissions

## License

MIT © 2026 Alyta Phoenix — see [LICENSE](LICENSE).
