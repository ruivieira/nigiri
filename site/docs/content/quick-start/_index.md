+++
title = "Quick Start"
weight = 1
[extra]
group = "Getting Started"
+++

# Quick Start

Install Nigiri, connect a provider, run a first session. A few minutes, start to finish.

## Install

### Linux / macOS

```sh
# Download and read the script first (don't blindly trust shell scripts).
curl -fsSL https://nigiri.sh/install.sh -o install.sh
cat install.sh

# Then run.
chmod +x install.sh && sh install.sh
```

One-liner:

```sh
curl -fsSL https://nigiri.sh/install.sh | sh
```

Installs to `~/.local/bin`. Override with `NIGIRI_INSTALL_DIR`.

### Windows (PowerShell)

```powershell
# Download and read the script first (don't blindly trust remote scripts).
irm https://nigiri.sh/install.ps1 -OutFile install.ps1
Get-Content install.ps1

# Then run.
.\install.ps1
```

One-liner:

```powershell
irm https://nigiri.sh/install.ps1 | iex
```

### Windows (Git Bash)

```sh
curl -fsSL https://nigiri.sh/install.sh | sh
```

Both install to `%LOCALAPPDATA%\nigiri` and add it to your user PATH. Override with `NIGIRI_INSTALL_DIR` / `$env:NIGIRI_INSTALL_DIR`.

### Living on the edge (main branch)

```sh
cargo install --locked --git https://github.com/ruivieira/nigiri.git nigiri
```

Building from source needs a C/C++ toolchain and cmake.

### With Nix

```sh
nix run github:ruivieira/nigiri
```

Or download a pre-built binary from [GitHub Releases](https://github.com/ruivieira/nigiri/releases/latest).

## Connect a provider

```bash
nigiri auth login              # interactive picker (OAuth or API key)
export ANTHROPIC_API_KEY=... # or just export a key
```

Anthropic, OpenAI, Google, Ollama, and friends all work; multiple keys in one var rotate on rate limits. Every env var and model catalog is in [Providers](/docs/providers/).

## First session

From a repo:

```bash
nigiri
```

Type what you want done, press Enter, watch it work. Worth knowing on day one:

- **Permissions.** File edits inside the repo run freely. `bash` and web tools ask first: `y` allows once, `s` for the session, `a` for the project. Deny rules always win, and `/yolo` skips the prompts. Details in [Permissions](/docs/permissions/).
- **Plan mode.** `Tab` toggles it. The agent may only write the plan file. When a turn ends with a changed plan, you review it, and approving goes back to build mode. `Ctrl+T` reopens the review.
- **Models.** `/model` switches mid-session.
- **Sessions.** `Ctrl+N` in `/sessions` starts a second session while the first keeps working, and `/sessions` jumps between them. `/new` replaces the current one. Tomorrow, `nigiri --continue` resumes where you left off.
- **Slow commands.** `Ctrl+B` moves a running build or subagent to the background and the agent carries on. See [Background Tasks](/docs/background-tasks/).
- **Your shell.** Prefix input with `!` to run a command yourself (`!cargo test`). `!!` hides command and output from the agent.
- **Escape hatch.** `Esc Esc` cancels a streaming response. When idle, it rewinds instead.
- **Help.** `/help` lists every keybinding, and so does `Ctrl+H` on terminals that can tell it from Backspace. Or see [Keybindings](/docs/keybindings/).

## Default model (optional)

```lua
-- ~/.config/nigiri/init.lua
nigiri.setup({
    provider = {
        default_model = "anthropic/claude-sonnet-4-6",
    },
})
```

Without it, Nigiri remembers the last model you used.

## Teach it your project

Nigiri loads `AGENTS.md` (or `CLAUDE.md`, `.cursorrules`, and friends) from your repo automatically. Per-project settings live under `.nigiri/`:

```
.nigiri/
├── init.lua           # overrides global config
├── permissions.toml   # permission rules
├── mcp.toml           # MCP server config
├── commands/          # custom slash commands (.md files)
└── skills/            # project skills (each dir has a SKILL.md)
AGENTS.md              # always in context
AGENTS.local.md        # personal per-project instructions (gitignored)
```

A project `.nigiri` directory can run code, so Nigiri asks once per folder before
loading it. `AGENTS.md`, commands and skills load either way. See
[Folder Trust](/docs/folder-trust/).

Which instruction file wins, when subdirectory rules load, and how skills and memory fit together: [Context](/docs/context/). All settings: [Configuration](/docs/configuration/).
