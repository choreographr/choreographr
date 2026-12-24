# Choreographr

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue" alt="Apache 2.0"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-2024_edition-orange" alt="Rust 2024"></a>
  <img src="https://img.shields.io/badge/providers-208+-brightgreen" alt="208+ providers">
  <img src="https://img.shields.io/badge/wire_protocols-3-lightgrey" alt="3 wire protocols">
  <a href="https://t.me/choreographr"><img src="https://img.shields.io/badge/Telegram-Choreographr_Community-2CA5E0?logo=telegram&logoColor=white" alt="Telegram community"></a>
</p>

Choreographr is an all-purpose, extensible AI agent written entirely in Rust.
It has a client/server architecture and can run many sessions simultaneously —
locally or in the cloud. LLM-generated code can run in a sandboxed RISC-V VM,
giving complete security and observability.

## Highlights

- **Client / server** — one daemon runs your sessions; clients attach over a
  local Unix socket or a Noise-encrypted TCP connection (IK, or XX for first
  contact) and can disconnect freely. The primary client is the fullscreen
  terminal UI `choreo-tui`; a desktop/Android/iOS GUI (`choreo-gui`), a Telegram
  bridge (`choreo-im`) and an ACP editor bridge (`choreo-acp`) live in the same
  workspace.
- **Sandboxed RISC-V VM** — the model can write Rust snippets (or supply
  bytecode) that run in an isolated VM as a tool-scripting language, or as a
  safe replacement for the shell tool.
- **Sessions & subsessions** — persisted, hierarchical sessions with undo/redo.
  Subsessions are real sessions the model can spawn and interact with; they
  report back when done and can spawn their own subsessions.
- **Any model** — OpenAI Chat Completions and Responses, Anthropic Messages, and
  Gemini across 208 providers from a models.dev catalog, with OAuth sign-in and
  refresh, per-account overrides, and prompt-cache affinity and warming.
- **MCP client** — stdio and Streamable HTTP MCP servers with tool discovery,
  resources, progress and live catalogue refresh, configured per daemon or per
  project (project servers are gated behind trust).
- **A rich tool set** — file, search, shell, git, HTTP and PDF tools; vision
  input; image generation and editing; local headless-browser web-page rendering;
  blockchain queries; X/Twitter; persistent agent databases; and the RISC-V VM.
- **Encrypted keystore** — credentials are encrypted per-credential with X25519
  ECDH + HKDF + AES-256-GCM; each daemon is bound to one client-held unlock key.
- **Fast terminal UI** — event-driven and immediate-mode, with O(1) scrolling and
  streaming, inline images, selection/copy, and workspace-manager reporting.
- **Self-hosted** — a single-user daemon with owner-only local trust; there is no
  telemetry.

## Install

Prebuilt releases ship two binaries — `choreographr` (the daemon) and
`choreo-tui` (the terminal client) — for Linux (x86_64 and aarch64, glibc 2.28),
macOS (Apple Silicon and Intel), FreeBSD (x86_64), Windows (x86_64), and
Android/Termux (aarch64). No Rust or Zig toolchain is required.

**macOS (Homebrew):**

```bash
brew tap choreographr/choreographr
brew install choreographr
brew services start choreographr
```

**Any supported platform — the curl installer:**

```bash
curl -fsSL https://choreographr.com/install.sh | sh
```

Linux also has `.deb` and `.rpm` packages, Termux has a `.deb`, Windows has a
`.zip`, and `cargo binstall choreographr` fetches the prebuilt tarball — see the
[releases page](https://github.com/choreographr/choreographr/releases) and the
[installation guide](https://choreographr.com/agent/docs/installation/) for
every route. Installing from source needs Rust 1.100+ and Zig; run
`cargo install choreographr choreo-tui choreo-im choreo-acp`.

Installers place the user service but never enable it. Start the daemon with
`systemctl --user enable --now choreographr` (Linux), `brew services start
choreographr` (macOS), or just run `choreographr` in a terminal — then start
`choreo-tui`.

## Documentation

- **[choreographr.com/agent/docs](https://choreographr.com/agent/docs/)** — the
  full reference:
  [quick start](https://choreographr.com/agent/docs/quick-start/),
  [configuration](https://choreographr.com/agent/docs/configuration/),
  [accounts & providers](https://choreographr.com/agent/docs/accounts-and-providers/),
  [terminal client](https://choreographr.com/agent/docs/terminal/),
  [slash commands](https://choreographr.com/agent/docs/slash-commands/),
  [tools](https://choreographr.com/agent/docs/tools/),
  [security](https://choreographr.com/agent/docs/security/),
  [concepts](https://choreographr.com/agent/docs/concepts/),
  [architecture](https://choreographr.com/agent/docs/architecture/),
  [testing & development](https://choreographr.com/agent/docs/testing/), and the
  [roadmap](https://choreographr.com/agent/docs/roadmap/).
- **[ARCHITECTURE.md](ARCHITECTURE.md)** — a deep dive into the daemon's
  threading model, provider architecture, tool system, and session data model.
- **[RELEASE.md](RELEASE.md)** — the release runbook.

## Comparison to other agents

Feature matrix against other AI agent projects, ordered by GitHub ⭐ descending
after Choreographr.

| Feature | Choreo | openclaw | hermes | opencode | codex | pi | goose | langgraph | buzz | openwork | t3code | OpenMinis | mercury | tau | maka-agent | zero | turnstone |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Language | Rust | TypeScript | Python | TypeScript | Rust | TypeScript | Rust | Python | Rust | TypeScript | TypeScript | Swift/Kotlin | TypeScript | Python | TypeScript | Go | Python |
| Daemon + multi-client | ✅ | ✅ | — | server | — | — | server | — | ✅ | ✅ | ✅ | — | ✅ daemon | — | ✅ | — | server |
| Concurrent sessions | ✅ daemon | ✅ gateway | ✅ capped | ✅ server | ✅ threads | — | ✅ server | ✅ framework | ✅ | — | ✅ | — | ✅ | — | ✅ | ✅ pool | ✅ |
| Providers | 208/3 proto | 40+ | 34 | 15 | 1 (OpenAI) | 42/9 proto | 39 | agnostic | agnostic | agnostic | 5 (drives) | 8 | 6 | 28 | multi | 36 | 5 |
| OAuth | sign-in + refresh + rotation (PKCE/device) | ✅ | ✅ 6× | ✅ | ✅ ChatGPT | ✅ | — | — | — | ✅ | — | ✅ | ✅ device | ✅ | ✅ subs | ✅ | ✅ MCP |
| Credential rotation/fallback | retry only | ✅ failover | ✅ pool | — | — | — | — | — | — | — | — | ✅ fallback | ✅ | — | — | — | ✅ |
| Tool permission gating | coming | ✅ | env-only | ✅ | ✅ | — | ✅ | — | — | — | ✅ | ✅ | ✅ | — | ✅ | ✅ | ✅ judge |
| Compaction | coming | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | — | ✅ | — | — | ✅ | — | ✅ | ✅ | ✅ | ✅ |
| Sandbox | RISC-V VM · Landlock/Seatbelt coming soon | Docker/SSH | Docker/SSH | — | ✅ sandbox | — | — | — | — | — | — | iSH/PRoot | — | — | — | seccomp eng. | OpenShell |
| Subagents | subsessions | swarm | delegation | ✅ | ✅ | — | — | subgraphs | agent pool | — | — | — | ✅ | — | ✅ graph | specialists | workstreams |
| Skills (SKILL.md) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | — | — | — | ✅ | — | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| MCP client | ✅ | ✅ | ✅ | ✅ | ✅ | — | ✅ | — | ✅ | ✅ meta | — | ✅ | — | — | ✅ | ✅ | ✅ (OAuth) |
| ACP | bridge | bridge | ✅ | ✅ | — | — | server | — | harness | — | — | — | — | — | — | ✅ | — |
| IM surfaces | Telegram | 25+ | 20+ | — | — | — | — | — | chat natively | — | — | — | CLI/Web/Telegram | — | — | — | 2 |
| Web search | coming | ✅ | ✅ | ✅ | ✅ | — | — | — | — | — | — | — | ✅ | — | ✅ | ✅ | ✅ |
| Hooks/lifecycle | coming | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | — | ✅ | — | — | — | — | — | — | ✅ | — |
| Plugins | coming | ✅ | ✅ | ✅ | ✅ | ✅ | — | — | — | ✅ | — | — | — | — | — | ✅ | — |
| Cron/scheduling | coming | — | ✅ | — | — | — | ✅ | — | ✅ | — | — | — | ✅ | — | ✅ | ✅ | — |
| Long-term memory | coming | ✅ | ✅ | — | ✅ | — | — | ✅ | — | — | — | ✅ | ✅ | — | — | — | ✅ |
| Encrypted creds | ✅ unique | ✅ | — | — | ✅ keyring | — | ✅ keyring | — | NIP auth | ✅ | ✅ | ✅ keychain | — | 0600 | — | ✅ | ✅ Fernet |
| Storage | redb | SQLite | SQLite | event src | SQLite | JSONL | SQLite | SQLite/Postgres | Postgres | fs | — | SQLite | SQLite+JSONL | JSONL | SQLite | fs JSONL | SQL/Postgres |
| Metrics | ✅ | ✅ OTel | — | — | ✅ OTel | telemetry | telemetry | — | — | — | — | — | — | — | — | — | ✅ |
| Undo/redo | ✅ | — | ✅ | — | — | branch | — | time-travel | — | — | — | — | — | — | — | rewind | replay |
| Context fingerprints | ✅ | — | — | — | — | — | — | — | — | — | — | — | — | — | — | partial | ✅ |

## Community

Join the [Choreographr Community](https://t.me/choreographr) on Telegram for
announcements, questions, show-and-tell, and development chatter.

## Contributing

Issues and pull requests are welcome.
[Testing & development](https://choreographr.com/agent/docs/testing/) covers
building from source, the test runners, and the `just` workflows, and
[AGENTS.md](AGENTS.md) documents the repository conventions. Run `just pre-commit`
before opening a PR.

## License

[Apache License 2.0](LICENSE)

The GUI is built with [Slint](https://slint.dev), used under the Slint
Royalty-free Desktop, Mobile, and Web Applications License.

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)
