<p align="center"><img src="app/public/icon.svg" width="96" alt="Yi Console"></p>

<h1 align="center">Yi Console</h1>

<p align="center">Use and manage all your AI coding tools from one window, on this machine or your servers, from desktop or phone.</p>

<p align="center"><a href="README.md">简体中文</a> · English</p>

---

AI coding tools like Claude Code and Codex live in the terminal. Several sessions mean several terminal windows; switch computers or close the terminal and a half-finished task is out of sight; checking progress from your phone is a hassle.

Yi Console brings them together:

### Multi-tool sessions & chat
- **Many tools, one interface**: Claude Code, Codex, Cursor, Kiro, Qoder, CodeBuddy, Antigravity, OpenCode, Pi, GitHub Copilot, Kimi Code, TRAE, Goose, Amp, Devin, Grok, plus plain terminals, standalone file workspaces, and standalone Web Browser sessions.
- **Sessions that don't die**: a background service on each machine hosts every session. Close the window, put the computer to sleep, or send the phone app to the background, and the tools keep working; come back and pick up where you left off. Android also includes a dual-process background service for persistent connections and native notifications.
- **Seamless chat & terminal workflow**: switch any session between the chat view (messages, tool calls, file changes, approval buttons) and the tool's own terminal UI without losing context. Steer active turns mid-flight (Claude Code, Codex, Antigravity, Qoder, CodeBuddy, Kiro, Pi, Grok), queue messages durably across daemon restarts, invoke `/<skill>` commands uniformly across tools, render Mermaid diagrams and KaTeX math, and jump around with the prompt outline and history bar.
- **Continue earlier work**: batch-import external CLI history grouped by project (without spawning processes), `@`-reference other sessions, or hand a session over to another AI tool via `yi_console`.

### Workspace, Git worktrees & AI code review
- **A handy code workspace**: file tree and CodeMirror editor, `Ctrl/Cmd+Click` Go to Definition and Peek References (20+ built-in languages plus Universal Ctags fallback), independent diff tabs with a VS Code-style overview ruler, regex search and replace, port forwarding, and a bottom terminal panel.
- **Git worktree isolation & per-turn checkpoints**: new sessions in Git repos default to an isolated worktree with automatic semantic session/branch naming, live branch renaming, and a branch/worktree manager. Hidden per-turn git checkpoints let you inspect and edit Uncommitted, Branch, or single-Turn diffs.
- **Cross-tool read-only AI review & side chats**: open parallel read-only AI code reviews or helper side chats right inside the workspace panel, view inline diff review cards, filter by severity, and adopt findings into the main session in one click.

### Browsers, computer use & AI extensions
- **Standalone Web Browser & AI browser**: browse across multiple tabs with persistent cookie/cache containers, global shared bookmarks, a downloads manager, F12 DevTools, and a built-in Ask AI copilot (natively embedded via WebView2 on Windows, with one-click switch to host Chrome CDP). You can also enable the AI browser inside any chat session so the AI operates an isolated Chrome / Edge, inspects network requests and the console, and streams live in the panel where you can take over or stop it at any time.
- **Computer use**: the AI operates the signed-in Windows or macOS desktop of a host — opens apps, clicks, types, and brings screenshots back to the chat.
- **Cross-tool long-term memory & external MCP**: host-wide and per-project personal Markdown memory (stored outside git repositories) delivered progressively to all 7 AI tools, with confirm/undo controls and import from `.cursor/rules`, `CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, etc. External MCP servers are configured once per host and assigned per tool.
- **Bots & connectors** (desktop app): always-on AI sessions connected to sandboxed WASM connectors such as GitHub and Feishu, with SOPs, scheduled routines, draft approvals, tiered memory, and automated task spawning — only calling you when a person is needed. Phones can view and manage them remotely.

### Overview, accounts & remote access
- **Overview board, multi-account & usage insights**: a four-column status board (Needs You, Running, To Review, Idle / Ended), a collapsible New Session insights card (tokens, cost, 365-day activity heatmap, multi-host and custom date filters), and a parallel multi-account Quota view. Save multiple logins and API keys per tool, switch accounts in-session, fail over automatically when quota runs out, and auto-continue once quota resets.
- **Remote machines**: connect to servers over SSH with automatic background service deployment on first connect — nothing to install by hand and no ports opened. Reach computers on a home or office network from your phone or another computer via QR pairing through an end-to-end encrypted relay.

Runs on Windows, macOS and Linux desktops, and on Android phones (with a dual-process background service and native in-app browser; you can also build an iOS development package yourself). The desktop and Android apps update themselves in the app. The UI is available in English and Chinese.

## Install

1. Download the package for your system from [Releases](../../releases):

   | System | File |
   |---|---|
   | Windows | `*-setup.exe` or `.msi` |
   | macOS | `.dmg` |
   | Linux | `.deb`, `.rpm` or `.AppImage` |
   | Android | `.apk` |

   The packages aren't code-signed yet: on Windows, SmartScreen may warn you; click "More info → Run anyway". On macOS, the first time, right-click the app in Finder and choose "Open".

2. Install and log in to at least one AI coding tool on the machines you'll use:

   | Tool | Setup |
   |---|---|
   | Claude Code | install `claude` and log in |
   | Codex CLI | install `codex` and log in |
   | Cursor CLI | install `cursor-agent`, run `cursor-agent login` |
   | Kiro CLI | install `kiro-cli` and log in |
   | Qoder CLI | install `qodercli`, run `qodercli login` |
   | CodeBuddy Code | `npm i -g @tencent-ai/codebuddy-code`, run `codebuddy` and type `/login` |
   | Antigravity CLI | Install `agy` and run it once to sign in (`agy acp --login` on a remote host) |
   | OpenCode | Install `opencode` and run `opencode auth login` (or use built-in free models) |
   | Pi | Install `pi` (`@earendil-works/pi-coding-agent`) and run `pi auth login <provider>` or set a provider API key |
   | Devin CLI | Install `devin`, run `devin auth login` or configure `WINDSURF_API_KEY` |
   | Grok Build | Install `grok` (`@xai-official/grok`), run `grok login --device-auth` or configure `XAI_API_KEY` |

   You can also skip the AI tools and use it just as a terminal, file workspace, or browser.

## Quick start

1. Open Yi Console — it opens directly onto the New Session page. "Local" starts and connects to the background service automatically, with nothing else to install.
2. Pick a host, working directory (Git repos default to an isolated worktree so parallel sessions don't collide), tool, and chat or terminal view.
3. Describe what you want in the input box. When the AI wants to edit files or run commands, an approval card appears; you can also change permission mode ("Accept Edits" or "Bypass All") at the bottom left of the input box, and steer mid-turn or queue follow-up messages while the AI is working.
4. Click the workspace button at the top right to browse and edit files, `Ctrl/Cmd+Click` to jump to definitions, inspect Uncommitted / Branch / Turn diffs, or start a read-only AI code review or side chat.
5. Closing the desktop window won't interrupt AI sessions — the background service keeps them running so you can pick up where you left off when you reopen the app. While the app is running (or in the background on Android), you'll also receive system notifications when a turn finishes or needs approval.

See the [user guide](docs/guide.en.md) for more.

## Connecting to other machines

- **SSH servers**: click "Add / Manage Hosts" in the sidebar (or open Settings via the bottom-left gear → Connection & Remote) to add a host, or import from `~/.ssh/config`. On first connect, Yi Console uploads and starts the background service on the server automatically. Nothing needs to be installed on the server by hand, and no ports are opened there.
- **Reaching this computer from a phone or another computer**: when the computer is on an internal network that can't be reached from outside, go through a relay. First deploy the relay (a small standalone program) on a server with a public address, then generate a QR code under Connection & Remote on the computer and scan it with your phone to pair. Data is end-to-end encrypted; the relay can't see the content.

See [Remote access and relay](docs/remote.en.md) for step-by-step instructions.

## How it works

```
  Desktop / mobile app                     Browser (yi-web, for development)
        │
        ├── local ───────────────── yi-agentd ── Claude Code / Codex / Cursor / Kiro / Qoder / CodeBuddy / Antigravity / OpenCode / Pi / Devin / Grok / … / terminal / files / browser
        ├── SSH ─────────────────── yi-agentd ── …
        └── relay (end-to-end) ──── yi-agentd ── …
```

Each machine runs a background service, `yi-agentd`, which starts and hosts the AI tool processes and stores session logs. It only talks over a local socket / named pipe and listens on no network ports; remote access always goes through SSH or the relay. The app is just the interface: after a disconnect, it reconnects and resumes receiving messages where it stopped.

## Documentation

- [User guide](docs/guide.en.md): sessions, the input box, terminals, files and changes, shortcuts, notifications, where data lives
- [Remote access and relay](docs/remote.en.md): SSH hosts, connecting through a relay, deploying a relay server, network proxies
- [Computer use](docs/computer-use.en.md): what is supported, permissions, how to use it
- [External MCP servers](docs/mcp.en.md)
- [Writing Bot connectors](docs/connectors.en.md)
- [Development guide](docs/development.en.md): building from source, project layout, packaging and releases
- [Relay security design](docs/relay-security.en.md)
- [Adding a new AI tool](docs/adding-a-tool.en.md)

## Contributing

Issues and pull requests are welcome. See the [development guide](docs/development.en.md) to build from source; `python3 scripts/build.py --list` is the shared entry point for local components and CI platform installers. Read [AGENTS.md](AGENTS.md) before changing code for the project layout and conventions.

## License

[MIT License](LICENSE)

Claude Code, Codex, Cursor, Kiro, Qoder, CodeBuddy, Antigravity, OpenCode, Pi, Devin and Grok are trademarks of their respective owners; Yi Console is not affiliated with these companies. Tool icons in the UI come from [@lobehub/icons](https://github.com/lobehub/lobe-icons) (MIT) and the respective open-source project marks (MIT).
