# Choreographr

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue" alt="Apache 2.0"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-2024_edition-orange" alt="Rust 2024"></a>
  <img src="https://img.shields.io/badge/providers-208+-brightgreen" alt="208+ providers">
  <img src="https://img.shields.io/badge/wire_protocols-3-lightgrey" alt="3 wire protocols">
  <a href="https://t.me/choreographr"><img src="https://img.shields.io/badge/Telegram-Choreographr_Community-2CA5E0?logo=telegram&logoColor=white" alt="Telegram community"></a>
</p>

## What is Choreographr?

Choreographr is an all-purpose extensible AI agent system written entirely in Rust. It has a client/server architecture and can run many sessions simultaneously. It can be run locally or in the cloud. LLM generated code can be run in a sandboxed RISC-V VM for complete security and observability.

### All Purpose

Choreographr is an all-purpose agent. It can be used for software development, a personal / business agent, or as a research tool. It can run on your desktop or in the cloud.

## Documentation

Full, always-current documentation — installation, configuration, the tool
reference, and the architecture deep dive — lives on the website at
**[choreographr.com](https://choreographr.com/agent/docs/)**. This README covers
the essentials; the website is the reference for the details.

## Community

Join the [Choreographr Community](https://t.me/choreographr) on
Telegram for announcements, questions, show-and-tell, and development
chatter.

[![Telegram](https://img.shields.io/badge/Telegram-Join_the_community-2CA5E0?logo=telegram&logoColor=white)](https://t.me/choreographr)

### Client / Server Architecture

Choreographr was designed from the beginning to have a separation of concerns between the server software that actually runs the sessions and the clients that can connect and disconnect any time.

The client can either run on the same computer as the server agent (via local socket), or the server can be anywhere else on your local network or the Internet. When not connecting locally the client connects to the server via a [Noise](https://en.wikipedia.org/wiki/Noise_Protocol_Framework)-encrypted TCP connection: Noise IK against the server key the client has pinned, or Noise XX for first contact, where the client does not yet know the server's key. Because the server can live anywhere and is reachable over encrypted TCP, it can also be accessed from mobile devices — for example, chatting with your agent on the go via the `choreo-im` Telegram bridge.

Client/server communication is encoded in [MessagePack](https://msgpack.org/) in *named* mode — a self-describing, compact binary format with broad language support (struct field names and enum variant names travel on the wire, so the format is evolution-safe for future mobile/web/third-party clients). [Postcard](https://postcard.jamesmunns.com/) remains only on internal Rust-only channels: the RISC-V VM↔host protocol and encrypted credential storage.

Delivery is **lossless**: the daemon never drops a broadcast message. Each connected client gets an unbounded queue drained by its own writer thread, so a slow client can never stall a session or the daemon loop — memory is bounded instead by **lag-based eviction** (per-client 64 MiB cap, 512 MiB daemon-wide). A client that falls too far behind receives a best-effort `Evicted` advisory and is disconnected; it reconciles on reconnect via the attach/snapshot path. Final turns ride a single `TurnAppended` delivery — a `SessionEvent` wrapped in the `DaemonMessageType::Session { session_id: Option<u64>, event }` envelope (protocol v4) — so the live stream and the recorded turn can never diverge.

Currently the primary client is **`choreo-tui`** - a fullscreen terminal UI.

Other clients being developed: 

- **`choreo-gui`** — Desktop/Android/iOS GUI built with [Slint](https://slint.dev) 1.19 on the Skia renderer — one renderer for desktop, Android and iOS, no webview. Desktop runs through the winit backend; Android is a NativeActivity packaged by Gradle + [cargo-ndk](https://github.com/bbqsrc/cargo-ndk) from the `android/` project (`just gui-android` builds a debug APK, `just gui-android bundleRelease` the AAB Google Play needs); iOS builds via `scripts/build-ios.sh` + the `ios/` Xcode scaffold (Rust staticlib, `ios/main.m`, the Swift host). On iOS the GUI runs an **embedded in-process daemon** (Mobile tool policy, sandbox-safe) and can register the **on-device tools** — `clipboard_write`, `clipboard_read`, `open_url`, and `notify` — over a C-ABI bridge to the Swift host (`ios/IosToolHost.swift`), all Direct-only (not callable by the LLM) and permission-free. A toolbar toggle, **On-device tools**, controls whether the bridge is handed to the embedded daemon; it persists to `gui-settings.toml` in the app's config and, because tool registration happens at daemon construction, a change **takes effect on the next app start**. Caveats: running the app still needs a Mac or a device (the Rust event loop boots at runtime, which a compile-check host cannot exercise); clipboard and open_url work in the iOS simulator, while local-notification behavior differs (the simulator suppresses some presentations and the notification permission prompt timing varies); desktop and Android builds are unchanged — the setting, the bridge, and the tool group do not exist there.
- **`choreo-im`** — instant-messaging bridge (Telegram, more platforms coming) - chat with your agent on the go! Its own crate (build with `cargo build -p choreo-im`); not part of the prebuilt release binaries.
- **`choreo-acp`** — ACP bridge so ACP-compatible editors (Claude Code, Cline, …) can drive Choreographr sessions over JSON-RPC. Its own crate (build with `cargo build -p choreo-acp`); not part of the prebuilt release binaries.
- **`choreographr`** — Choreographr servers will be able to connect to other servers to deploy work elsewhere.

### RISC-V Virtual Machine

The LLM can invoke the RISC-V VM (powered by [CKB VM](https://github.com/nervosnetwork/ckb-vm)) by either providing a Rust snippet, or pre-compiled bytecode. Other languages will be supported in future.

This has 2 main purposes:
- a tool call scripting language - the LLM can quickly write a little script to call tools with custom logic
- a complete replacement for the shell tool. Giving the LLM direct access to the shell is potentially very dangerous. Disabling the shell tool and doing everything via the VM provides complete control and observability.

### Browsing the web

The `retrieve_webpage` tool renders a URL in a **local** headless Chromium/Chrome (preferring chromium; a binary must already be installed — there is no auto-download) and returns the page's HTML, plain text, a PNG screenshot (inline or to an `output_path`), or a PDF (to `output_path`). URLs may use the `http`, `https`, or `file` scheme — `file://` renders a local file directly in the browser. Pass `webgl: true` to enable WebGL-capable rendering (new-headless Chromium with ANGLE/SwiftShader software GL) so canvas/3D pages render instead of coming back blank; the result then reports the WebGL version obtained, or that no context could be created. It runs locally and offline; for cloud-hosted headless rendering, see the Cloudflare Browser Run / Kitesurf research in this project's history.

### Multiple live sessions

Each server can run multiple sessions simultaneously (only limited by system resources). Sessions are stored in the database and only "woken-up" when a client connects to them.

Rather than having a multi-session terminal multiplexor, you can manage all your sessions directly from a client program.

Sessions can read each other's conversations: the `read_session` tool returns
another session's user messages, assistant responses, and reasoning text (given
its ID from `list_sessions`), so a result researched in one session can be
reused in another. It reads the most recent turns by default and reports the
assistant's displayed reasoning, but never the raw tool-input/output or the
opaque reasoning artifacts (encrypted provider blobs / thinking blocks) — those
stay inside the daemon.

Sessions have undo/redo functionality. If an LLM is mis-prompted it is often better to remove the prompt than to prompt more to try to "fix it".

### Hierarchical Sessions

Many agents support the concept of "subagents". Choreographr has "subsessions". This enables work to be broken up into manageable chunks and potentially worked on in parallel.

In Choreographr, the LLM or VM can start new sessions that will report back once they are finished. Subsessions are real sessions that can be interacted with like any other session. The user can pause them and provide additional prompting. Subsessions can invoke their own subsessions as necessary.

### Agent databases

LLMs can create persistent key/value databases. The LLM / VM can store data and retrieve it at a later time.

### High performance Multithreaded Architecture

Currently the codebase doesn't use any async code - this reduces the complexity of the codebase significantly. It uses real kernel threads with event loops and message passing. Mutable state is not shared between threads (except for the message passing). Everything is event driven without polling.

The one exception is the optional `blockchain` feature: the `choreo-blockchain` crate (linked only then) holds a tokio sidecar runtime for the async alloy/subxt clients, and the daemon calls its synchronous `execute_*` entry points.

choreo-tui is entirely event driven, and runs in immediate mode. The terminal is updated immediately upon receiving a keystroke or networking event. There is no maximum framerate. Additionally, it has O(1) scrolling and O(1) streaming. It is ultra-smooth!

### Encrypted Keystore

Credentials are encrypted per-credential with ECDH (X25519) + HKDF +
AES-256-GCM before being stored in the `redb` database. Each daemon's
keystore is governed by ONE client-held unlock key (the daemon stores only
the derived public binding, created once via the `BindKeystore` wire path —
TOFU-once, no rotation). A client holds one unlock key per daemon in
`known_servers.toml`; the binding key is freshly generated by the client at
auto-bind time and recorded before the bind is sent. Pre-held keys (a stored
per-daemon key, or the legacy raw `identity.pk` file, which is copied into
the store on first use and never deleted) only VERIFY existing bindings —
they never create one. The daemon starts locked and only decrypts
credentials into memory after an unlock.

### Maximum model compatibility

Currently Choreographr supports the following model APIs:

- **OpenAI**
    1. Chat Completions - used by almost all model providers
    2. Responses - including [programmatic tool calling](https://developers.openai.com/api/docs/guides/tools-programmatic-tool-calling) (gpt-5.6+ models)
- **Anthropic**
- **Gemini**

Other major APIs will be supported in future:

- AWS Bedrock Runtime
- Google Vertex AI
- Azure OpenAI (classic)
- AWS SageMaker
- gRPC-based inference servers (Triton, ONNX Runtime, TensorRT-LLM)
- Cohere native API
- AI21 native API
- Ollama native /api/chat

## Future Functionality

### Extensions

Extensions communicate with the choreographr server via a local socket. They will be able to hook into the operation of the server, for example to expose new tool calls. Similar to MCP (also supported). There will be blockchain extensions that enable reading and writing to EVM / Solana / Polkadot blockchains.


### Stored VM programs

Once the tool call ABI has stabilized, it will be possible for compiled Rust programs to be stored and executed when necessary.

### Cron

Programs will be able to run automatically at designated times.


### Sandboxing

While the VM itself is a perfect sandbox, tools are executed outside of this sandbox for example, if the shell tool is enabled. An OS-level sandbox will be required.

On Linux, [Landlock](https://landlock.io/) will be used. On macOS, [Seatbelt](https://theapplewiki.com/wiki/Dev:Seatbelt).
Windows does not have a good solution for this yet.


### Advanced Context Management

The session context needs to be divided between permanent and temporary context. Permanent context should be append-only (except when undoing) this ensures maximum cache hit rate. 

Currently, as with most AI agents, if the LLM wants to see a file it issues the `read_file` tool. This adds it permanently into the session context. A better solution is to have an `add_to_context` tool with the option to add it to the permanent or temporary context. If it is added the to temporary context it can be removed later by a `remove_from_context` tool.

### Git Worktree Support

**Status: planned — not yet implemented.** Subsessions currently run in series in the shared working tree (see AGENTS.md → Task Execution); the design below is what we intend to build on top of that.

To get the most out of subsessions, they need to run in parallel on the same codebase. The problem is that they will interfere with each other's work. The solution is for each subsession to work on its own branch in its own directory. This is where [Git Worktrees](https://git-scm.com/docs/git-worktree) come in. Once a subsession has finished committing in its own branch, the parent session can merge it into its own branch. Any merge conflicts can be resolved by the LLM.

The problem with worktrees is that programming languages such as Rust can have many gigabytes of build artifacts. If each worktree has to regenerate these it consumes CPU bandwidth, I/O bandwidth, storage space and is generally very slow. Copying the artifacts from the parent's tree reduces the CPU bandwidth, but is still a big problem.

The solution is to use CoW filesystems such as [BTRFS](https://en.wikipedia.org/wiki/Btrfs) so the file is only copied if it is re-generated by the subsession.

### Looping

A common scenario in agentic coding is to manually "loop" over the codebase changes until a certain goal is met. For example, after a new feature has been implemented a new session can be prompted to check the changes for bugs, potential refactorings, optimizations, security issues. The LLM will then make some recommendations. It will then be prompted to implement these. Once this is complete a new session is created to do it again. This process repeats until the LLM says it is ready, or only complains about very minor issues.

Choreographr will have an option to automate this process, so it can be left alone to complete the whole process without interaction.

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

## Install

Prebuilt releases ship exactly two binaries — `choreographr choreo-tui`
(`choreo-mcp` is a library-only crate and ships no binary; the `choreo-im`
and `choreo-acp` bridges ship only in source builds — `cargo build -p choreo-im`
/ `cargo build -p choreo-acp`) — for **Linux (x86_64 and aarch64)**, **macOS
(Apple Silicon and Intel)**, **FreeBSD (x86_64)**, **Windows (x86_64)**,
and **Android/Termux (aarch64)**. All installs below use prebuilt binaries; no
Rust or Zig toolchain is required. (The binaries are built by the GitHub
Actions `release` workflow on every `vX.Y.Z` tag — see RELEASE.md's
"CI builds" section.)

### macOS

**Homebrew (recommended).** The `choreographr/choreographr` tap provides a
prebuilt formula — no toolchain needed:

```bash
brew tap choreographr/choreographr
brew install choreographr
brew services start choreographr
```

The tap formula picks the archive by CPU at install time — Apple Silicon
machines get the native `aarch64-apple-darwin` tarball, Intel Macs the
`x86_64-apple-darwin` one — so the same three commands serve both.

`brew services` registers a **launchd agent**, so the daemon starts at login
and is kept alive — but only because you asked; nothing is ever auto-enabled.

Alternatives:

- **GitHub Releases tarball** — download
  `choreographr-<version>-aarch64-apple-darwin.tar.gz` (Apple Silicon) or
  `choreographr-<version>-x86_64-apple-darwin.tar.gz` (Intel — built for
  AVX2-class machines, i.e. every Intel Mac new enough to run macOS 26) from
  the
  [releases page](https://github.com/choreographr/choreographr/releases) and
  put the shipped binaries on your `PATH`. The binaries are unsigned, so
  Gatekeeper quarantines them: clear the attribute with
  `xattr -dr com.apple.quarantine /path/to/choreographr`, or right-click →
  Open once.
- **curl installer** — pinned version, SHA-256 verified:
  `curl -fsSL https://choreographr.com/install.sh | sh`
- **cargo binstall** — installs the prebuilt tarball, no toolchain:
  `cargo binstall choreographr`
- **cargo install** — builds from source; needs Zig at build time. `choreo-tui`,
  `choreo-im`, and `choreo-acp` are separate crates now, so the full suite is
  four crates: `cargo install choreographr choreo-tui choreo-im choreo-acp`
  (cargo supports multiple package specs on crates.io and with `--git`; from a
  local clone run one `cargo install --path <crate-dir>` per crate).

### Linux

Both Linux architectures ship: **x86_64** and **aarch64** (arm64). The
`.deb`/`.rpm` and the tarball are named for the arch — use the `x86_64` asset
on an Intel/AMD box and the `aarch64` asset on an arm64 one. All the Linux
artifacts are dynamically linked against **glibc 2.28** (the tarballs are
`x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu`, built with
cargo-zigbuild pinned to that floor), so they run on any Linux with glibc >=
2.28 — the RHEL 8 / AlmaLinux 8 / Rocky 8 family and every newer distro
(Debian 11+, Ubuntu 20.04+, Fedora 32+, SLES 15, ...). Musl-based systems such
as Alpine are not served by the prebuilt tarball.

- **Debian / Ubuntu** — install the `.deb` from the release (use `arm64`'s
  filename tag `aarch64`):
  `sudo apt install ./choreographr-<version>-x86_64.deb` (or
  `./choreographr-<version>-aarch64.deb`)
- **Fedora / RHEL / openSUSE** — install the `.rpm` from the release:
  `sudo dnf install ./choreographr-<version>-x86_64.rpm` (or
  `./choreographr-<version>-aarch64.rpm`)
- **Arch Linux (AUR)** — the prebuilt `choreographr-bin` package is **not yet
  published** (no maintainer account yet; AUR registration is closed). For now
  use the tarball/installer or `cargo install` below.
- **Any glibc distro** — tarball + installer, or cargo:
  `curl -fsSL https://choreographr.com/install.sh | sh` (the installer checks
  the host's GNU libc is >= 2.28 and errors on hosts without GNU libc) ·
  `cargo binstall choreographr` (prebuilt, no toolchain — fetches the prebuilt
  tarball from GitHub Releases for the host target; the Linux tarballs are
  glibc 2.28 builds named for the `-unknown-linux-gnu` target, so no `--target`
  is needed) ·
  `cargo install choreographr choreo-tui choreo-im choreo-acp` (source build,
  needs Zig — installs the daemon + TUI + bridges; from a local clone, one
  `cargo install --path <crate-dir>` per crate)

### FreeBSD (x86_64)

The `x86_64-unknown-freebsd` tarball is a native build against the FreeBSD base
system (clang/ld), shipped in the release.

- **Tarball + installer** — `curl -fsSL https://choreographr.com/install.sh | sh`.
  The installer puts the binaries in `~/.local/bin` and stages the `rc.d`
  script next to them. It never needs root; to run the daemon as a service,
  finish the system install explicitly:

  ```sh
  sudo install -m 0755 ~/.local/bin/choreographr.rc /usr/local/etc/rc.d/choreographr
  sudo sysrc choreographr_enable=YES
  sudo service choreographr start
  ```

  The `rc.d` script runs the daemon as an unprivileged `choreographr` user with
  `--base-dir /var/db/choreographr`; its header shows the one-time
  `pw useradd` / `install -d` to create that user and data directory.
- **cargo install** — builds from source; needs Zig at build time (a `zlob`
  build-script dependency):
  `cargo install choreographr choreo-tui choreo-im choreo-acp`.

### Windows & Android (Termux)

Windows has no package manager for this — grab the release asset and put the
shipped binaries on your `PATH`. Termux ships `pkg`/`dpkg`, so it gets a proper
`.deb` package (plus the tarball as a fallback):

- **Windows (x86_64)** — download
  `choreographr-<version>-x86_64-pc-windows-msvc.zip` from the
  [releases page](https://github.com/choreographr/choreographr/releases) and
  add the extracted `.exe` files to your `PATH`.
- **Android (Termux, aarch64)** — two options:
  - **`.deb` package (recommended)** — download
    `choreographr-termux_<version>_aarch64.deb` from the
    [releases page](https://github.com/choreographr/choreographr/releases)
    and install it inside the Termux shell:
    `pkg install ./choreographr-termux_<version>_aarch64.deb`. The
    binaries land in `$PREFIX/bin`; the package declares no dependencies (the
    binaries are static NDK/bionic executables) and runs no maintainer scripts
    (Termux's dpkg runs as the app uid, no root).
  - **Tarball fallback** — download
    `choreographr-<version>-aarch64-linux-android.tar.gz`, extract it inside a
    Termux shell, and copy the shipped binaries into Termux's bin directory:
    `cp choreographr choreo-tui $PREFIX/bin/ &&
    chmod +x $PREFIX/bin/{choreographr,choreo-tui}`. The
    binaries are plain NDK/bionic executables — no root, no Termux packages
    beyond the basics.

### Running the daemon

The daemon is a user service that **you** start — installers place
the service file but never enable it. One of:

```bash
systemctl --user enable --now choreographr       # Linux: unit ships with the .deb/.rpm and the tarball
brew services start choreographr                 # macOS: Homebrew launchd agent
launchctl load ~/Library/LaunchAgents/com.choreographr.daemon.plist   # macOS: non-Homebrew (curl installer)
sudo service choreographr start                  # FreeBSD: after installing the rc.d script (see FreeBSD above)
choreographr                                     # ...or just run it in a terminal
```

`--version` (on all five binaries) prints the version with the series' release
name — e.g. `choreographr <version> (<series name>)`, or the bare version for an
unnamed series.

The non-Homebrew launchd plist expects `/opt/homebrew/bin/choreographr` —
edit its `ProgramArguments` if your binaries live elsewhere. Once the daemon
is up, attach a client (`choreo-tui`; the bridges via `cargo run -p choreo-im`
/ `-p choreo-acp`)
and follow
[First conversation](#first-conversation) below. The daemon listens on the
Unix socket `$XDG_RUNTIME_DIR/choreographr.sock` and stores its data under
`~/.local/share/choreographr/` (see [Configuration](#configuration)).
You don't strictly need to start the daemon yourself: when `choreo-tui`'s
connection attempt finds nothing listening on the socket, it autostarts one
(a private daemon spawned with `--auto-exit`, which shuts down when the last
client disconnects; daemon logs land in
`$XDG_STATE_HOME/choreographr/daemon-<pid>.log`),
and a second `choreographr` refuses to start while another daemon is already
listening.

> **Zig?** Only source builds need it. Homebrew, the `.deb`/`.rpm`, the tarball,
> and `cargo binstall` all use prebuilt binaries — `cargo install` and the
> [Build from source](#build-from-source) path need the Zig toolchain.

## Build from source

Requires a [Rust toolchain](https://rustup.rs/) — minimum supported Rust version (MSRV) is **1.100** — and a [Zig toolchain](https://ziglang.org/) **0.17.1 or newer** (`brew install zig`), which `choreographr` needs to compile the `zlob` glob/walker dependency.

The repo builds on **nightly** Rust by default (`rust-toolchain.toml` pins `nightly`), which lets every `cargo` command — including per-crate ones like `cargo check -p choreo-proto` or `cargo test -p choreo-sanitize` — automatically apply the fast per-profile `-Z` compiler flags (`-Zshare-generics` in dev, parallel rustc frontend in dev and release). No opting in or remembering of flags is needed: a bare `cargo` command just builds fast. `rustup` auto-installs the pinned channel the first time you run `cargo` in the checkout:

```bash
brew install zig
cargo build --release
```

The **source uses no nightly-only features**, so the code also builds on any stable ≥ 1.100 (the MSRV floor — declared as `rust-version` in the workspace manifest, re-synced during the release preflight, and verified by `just msrv`, see [`RELEASE.md`](./RELEASE.md)). Stable builds are a supported but explicit opt-out, because the nightly-only flags we wire in hard-block stable *Cargo* — use the `just` recipes, which temporarily strip those flags for one command and restore them:

```bash
just build-stable   # build on stable (release by default)
just check-stable   # type-check on stable
just test-stable    # unit tests on stable
just msrv           # check the workspace on the declared MSRV floor itself
```

Start the daemon:

```bash
cargo run --release -p choreographr         # default log level: info
cargo run --release -p choreographr -- -v   # debug
cargo run --release -p choreographr -- -vv  # trace
cargo run --release -p choreographr -- -q   # warnings only
```

```bash
cargo run --release -p choreographr -- --log-file /tmp/choreo.log  # choose the log file's path (stderr is still mirrored)
```

Every binary writes a hardened, pid-keyed log file by default —
`{base}/log/<binary>-<pid>.log` under `--base-dir`, else
`$XDG_STATE_HOME/choreographr/<binary>-<pid>.log`, else the platform temp dir —
and the daemon and IM bridge also mirror every event to stderr (so `systemd`'s
journald keeps capturing them); the GUI and ACP adapter mirror only when their
stderr is a terminal. `--log-file <path>` only chooses the file's location: it
never changes the level and never mutes stderr, and the first line of every run
prints the resolved path. Logs older than a week (the suite's own and the
captured `mcp-*.log` server logs alike) are pruned on startup.

`RUST_LOG` supplies the directives when no `-v`/`-q` flag is given; explicit
flags win over it. Every binary in the suite shares this policy — the daemon,
TUI, GUI, IM, and ACP adapters all take the same `-v`/`-q` flags.

```bash
RUST_LOG=debug cargo run --release -p choreographr
```

Then a client — each is its own crate now:

```bash
cargo run --release -p choreo-tui      # terminal UI
cargo run --release -p choreo-gui      # desktop app
cargo run --release -p choreo-im       # IM bridge
cargo run --release -p choreo-acp      # ACP bridge for editors
```

Each client accepts the same `-v`/`-q` flags as the daemon and the same
`--log-file`. Every binary writes a hardened pid-keyed file
(`$XDG_STATE_HOME/choreographr/<binary>-<pid>.log`, or `{base}/log/...` under
`--base-dir`, else the platform temp dir — e.g. `tui-<pid>.log`, `gui-<pid>.log`,
`acp-<pid>.log`); the daemon and IM bridge also mirror to stderr, while the GUI
and ACP adapter mirror only on a terminal. `choreo-tui` also takes
`--attach <SESSION_ID>` to open a specific session at startup (the CLI form of
`/session switch <id>`), which lets a multiplexer or workspace manager resume on
the exact session it was showing.

### Terminals

`choreo-tui` uses a handful of terminal features — clipboard copy-on-select,
inline images, flicker-free frame redraws, and disambiguated modified keys such
as `Shift+Enter`. When the terminal it was launched in settles one of those as
unsupported, the welcome panel says which one and recommends terminals that
support it on your platform, then stays silent once nothing is missing. If you
see no advice, nothing about your terminal is costing you a feature.

Press `Alt+T` (or type `/terminal`) at any time for the **Terminal page**: a
read-only summary of what the client negotiated with this terminal — its
identity, version, platform, host layer and image protocol — the seven
escape-sequence features it checked (each marked supported, not supported, or
unknown, where "unknown" means the client could not settle the question and
never counts against you), and the copy-pasteable fix for every gap: the macOS
Option-as-Meta setting for the terminal it detected, the tmux lines below, or,
in a hosted pane, a note that terminal advice does not apply there.

On **macOS**:

| Terminal | Install |
|---|---|
| [Ghostty](https://ghostty.org) | `brew install --cask ghostty` |
| [iTerm2](https://iterm2.com) | `brew install --cask iterm2` |

On **Linux**:

| Terminal | Install |
|---|---|
| [Ghostty](https://ghostty.org) | your distribution's package, or build from source |
| [kitty](https://sw.kovidgoyal.net/kitty/) | `apt install kitty` (or `dnf install kitty`) |
| [WezTerm](https://wezfurlong.org/wezterm/) | your distribution's package, or [wezterm.org](https://wezfurlong.org/wezterm/) |

On **Windows**:

| Terminal | Install |
|---|---|
| Windows Terminal | `winget install Microsoft.WindowsTerminal` |
| [WezTerm](https://wezfurlong.org/wezterm/) | `winget install wez.wezterm` |

Android offers no recommendation: the terminal is the app you already chose.

#### macOS: Option as Alt

macOS composes a character for `Option+key` before any application sees it, so a
chord reaches the app as Meta only once the terminal is told to send Option as
one. Two cases need no setting: a layout that already maps Option to Meta (the
U.S. Standard and U.S. International layouts do), and any combination that
composes to no printable character. The setting, per terminal:

| Terminal | Setting |
|---|---|
| Ghostty | `macos-option-as-alt = true` in `~/.config/ghostty/config` (the U.S. Standard and U.S. International layouts already default to on) |
| kitty | `macos_option_as_alt both` in `~/.config/kitty/kitty.conf` |
| Alacritty | `[window] option_as_alt = "Both"` in `~/.config/alacritty/alacritty.toml` |
| WezTerm | `send_composed_key_when_right_alt_is_pressed = false` in `~/.wezterm.lua` (the right Option key composes by default; the left one already sends Alt) |
| iTerm2 | Profiles → Keys → Left/Right Option Key = **Esc+** |
| Terminal.app | Profiles → Keyboard → **Use Option as Meta key** |

The client spells that modifier the way the keyboard labels it, for the platform
it detected on this launch, so every surface agrees: on macOS every chord it
prints carries the Option glyph — the model selector is `⌥M`, not `Alt+M` —
while every other platform keeps `Alt+`.

#### tmux and other multiplexers

Under tmux, two settings let the client's features reach the pane. Put them in
`~/.tmux.conf` (or run them at tmux's `prefix + :` prompt):

```tmux
set -g extended-keys on
set -g allow-passthrough on
```

Frame synchronization additionally needs **tmux 3.7 or newer**; below that,
redraws tear. Zellij needs nothing — it forwards these features already. GNU
screen does not forward them at all, so run inside tmux or zellij instead.

A layer that owns the pane — a workspace manager hosting `choreo-tui` as one of
its panes — keeps its own screen model and forwards what it chooses, so the
panel's advice is to run the client in a terminal directly rather than to pick a
different terminal underneath the host.

#### Running inside a workspace manager

The client works as one pane of a terminal workspace manager (Herdr, Rex, or any
other). Run the **daemon as a user service** — a systemd user unit, launchd
agent, or the equivalent — and start the **client in the pane**, so restarting
the pane never takes the daemon and its sessions down with it.

Start the client with `--attach <SESSION_ID>` (the CLI form of
`/session switch <id>`): the pane then always opens the session it was showing
rather than whatever the daemon considers most recent. That flag is also what
makes a pane **resumable** after the pane or the host restarts, because the
client hands the host a resume command of the same shape.

Rebind the workspace manager's **prefix key** away from the chords the composer
binds: every client command is an `Alt+<key>` (or `Alt+Shift+<key>`) chord
(`Alt+M` models, `Alt+A` accounts, `Alt+T` terminal, `Alt+Q` quit, `Alt+Enter`,
`Alt+↑`/`Alt+↓`), so a host whose prefix is itself an `Alt+` chord swallows
those keys before the client sees them. A `Ctrl+`-based prefix leaves them
alone.

**Herdr** panes need no further setup: the client reports the attached session's
state (`working`, `blocked`, `idle`) and its resume command to the pane through
Herdr's own reporting command, so the host shows which pane needs attention and
can bring the session back in the same pane. Only the state word and a
one-line status leave the client — never a prompt, a response, or tool output —
and the whole feature is inert outside a Herdr pane.

**Rex** panes likewise need no extra configuration: session status reaches Rex
through the **Program Status Protocol** (OSC 7501, the same records the client
emits to any terminal that honours them), which Rex authors and implements.

### First conversation

Start `choreo-tui`. An **empty** session — one whose transcript has arrived and
holds no turns yet — shows a **welcome panel** carrying a single
line: the one thing left to set up and the exact key for it — no AI provider is
set up yet, an account still needs its API key, or this session has no account —
and once you are set up it invites your first message. A session whose transcript
is still loading shows an empty chat area with `loading` in the status bar, and a
session whose attach failed shows `error` there (re-enter it from the session
list to retry). Setting up takes three
steps:

1. **Add an account** — `Alt+A`, then `n`. Pick a provider (the most common
   ones are listed first; type to filter), keep the suggested account name or
   type your own, and paste the API key. The key is encrypted before it leaves
   the TUI. A provider that signs in with OAuth instead (e.g. a ChatGPT/Codex
   subscription) takes no key — create the account, then run
   `/login <account>` to sign in.
2. **Use it in this session** — automatic for a session that has no account
   yet: once the daemon confirms the key, the TUI stages the account for this
   session and asks which model to use. Otherwise select an account on the
   `Alt+A` page and press Enter, or run `/account <name>`.
3. **Choose a model and its reasoning effort** — the model picker opens for you
   after step 2 (the list fills in on its own while the daemon fetches it for a
   new account), and the reasoning dialog follows it with the effort levels that
   model supports. The account, the model and the effort are written to the
   session **together**, once the last of them is chosen; `Esc` at either step
   cancels the whole choice and leaves the session untouched, so a session can
   never end up with an account but no model.

`choreo-gui` opens the same setup as a **popup checklist** over an empty
session, with each step's controls built into it: pick a provider (or type its
id), keep or change the suggested account name, paste the API key, and click
**Save key**. Naming an existing account that has no key just adds the key.
Click **Later** (or ×) to close it; the toolbar's **Setup** button reopens it
at any time. As in the TUI, a session with no account selects the new account
once the daemon confirms the key and then loads its models; click one to finish,
and the popup closes. OAuth sign-in is not available in the GUI yet, so set up
an OAuth account from the TUI.

Then type a message and press Enter. Accounts can also be configured by hand in
`~/.config/choreographr/accounts.toml` (see [Configuration](#configuration)),
with a key added via `/add-key <service> <api_key>`.

If the TUI cannot reach or start the daemon, it exits right away and prints
the reason.

```
┌──────────────┐   Unix socket /     ┌──────────────┐   HTTP/SSE     ┌────────────────────┐
│  choreo-tui  │◄───────────────────►│              │◄──────────────►│  OpenAI-compatible │
│  (terminal)  │                     │              │                ├────────────────────┤
├──────────────┤                     │              │◄──────────────►│  Anthropic Messages│
│  choreo-gui  │◄───────────────────►│ choreographr │                ├────────────────────┤
│ (desk/Android)│   Noise TCP         │  (daemon)    │◄──────────────►│  Google Gemini     │
├──────────────┤                     │              │                └────────────────────┘
│  choreo-im   │◄───────────────────►│              │
│  (IM bridge) │                     │              │
├──────────────┤                     │              │
│ choreo-acp   │◄───────────────────►│              │   MCP subprocess servers
│  (ACP bridge)│                     └──────────────┘   RISC-V VM sandbox
└──────────────┘                                        redb database
```

## Crates

A Rust workspace of twenty crates (resolver = "3"):

See [ARCHITECTURE.md](ARCHITECTURE.md) for a deep dive into the daemon's
internals — threading model, provider architecture, tool system, and session
data model.

| Crate | Description |
|---|---|
| `choreographr` | Workspace root — declares ONLY the daemon binary; `cargo run -p choreographr` / `cargo install choreographr` select it via `default-run`. Workspace `default-members = [".", "choreo-tui"]` keeps a bare `cargo build` at the root producing daemon + TUI exactly as before the binary split |
| `choreo-daemon` | The core engine — binary `choreographr`. Unix socket server that validates credentials, manages persistent sessions (with sub-sessions and working directories), runs requests with a tool-call loop, and streams responses |
| `choreo-shared` | Leaf crate — shared binary-facing helpers: the release-name metadata (`release-name.txt`, compiled in for `--version` and the CI release title), the shared clap styling, and the `-v`/`-q` verbosity + log-level policy every CLI binary uses |
| `choreo-ai-protocols` | Provider protocols — OpenAI-compatible, Anthropic Messages, and Google Gemini clients, the `ProviderClient` trait, and the provider catalog (208 providers) |
| `choreo-sockreg` | Leaf crate — live provider-socket registry (force-close + RAII deregistration: transports unregister on drop, so only live connections are listed; opportunistic prune stays as a backstop) and TCP keepalive tuning; every provider HTTP connection registers here so cancels/suspends can un-block wedged readers |
| `choreo-power-events` | Leaf crate — platform suspend/wake notifications as crossbeam events (logind on Linux, IOKit on macOS, user32 suspend/resume callbacks on Windows, inert fallback elsewhere); best-effort over sockreg's kernel keepalives |
| `choreo-blockchain` | Blockchain tools — EVM (alloy) and Substrate/Polkadot (subxt) read-only queries plus the tokio sidecar runtime they run on; pulled in by the daemon's `blockchain` feature (off by default) |
| `choreo-content` | Choreographr Coordination Platform client — publish/retract items, revisions, profiles, and account pins against a Substrate content registry (content on IPFS, revisions via an event indexer, signed writes on a subxt tokio sidecar); pulled in by the daemon's `content` feature (off by default) |
| `choreo-proto` | Framed binary protocol (MessagePack named + length prefix) shared between clients and daemon |
| `choreo-sanitize` | Internal leaf crate — the single source of truth for the Unicode "spoofing" predicates (bidi/ZWSP escaping) and the shared tool-output byte budget + `...[truncated]` marker, used by the daemon, TUI, blockchain tools, and client |
| `choreo-image` | Leaf crate — the single raster and HEIC/HEIF decode path (EXIF orientation baked in for rasters, HEIC orientation applied by the `heifer` decoder from the container's own transforms; colour converted to sRGB on both paths — `moxcms` for a raster's embedded ICC profile, `heifer`'s own decode for a HEIC's profile or `nclx` description — with structured `DecodeError`s), shared by the daemon and the TUI so the model and UI paths cannot drift; it also owns the SVG parse/rasterize policy (`usvg` + `resvg`) — one nesting-depth cap (256) for markup the workspace does not control, one process-wide font database, and straight-alpha RGBA out of the premultiplied rasterizer |
| `choreo-keystore` | X25519 + ECDH/AES-256-GCM crypto library for the per-daemon unlock-key keystore |
| `choreo-transport` | Noise-encrypted transport over TCP (IK, or XX for first contact) |
| `choreo-mcp` | MCP (Model Context Protocol) client built on the official `rmcp` SDK — connects over a stdio subprocess or a remote Streamable HTTP endpoint, negotiates the protocol era (`server/discover` with an `initialize` fallback), lists paginated tools, and dispatches cancellable, deadline-bounded, concurrency-capped calls behind a blocking facade (one dispatcher thread per server). Streams server progress notifications as live output, drives the MRTR `input_required` retry loop, exposes a server's resources (list/read) as wrapper tools when the capability is declared, and opens a `subscriptions/listen` stream so a server that changes its tool or resource list refreshes the daemon's catalogue live (no restart). Tool names are sanitized to the provider-safe alphabet and capped at 64 chars (with a stable hash suffix on collision), a server config can set a `cwd`, a `disabledTools` list, and a per-server log file (`mcp-<slug>.log`), and a server that requires authorization fails with an actionable message naming the static-token and OAuth paths. The stdio read path is capped (a single oversized frame drops the connection instead of allocating without limit), and each server's in-flight calls are bounded by `maxConcurrentCalls` (default 4). Linked via the daemon's `mcp` feature, which is on by default (an embedder opts out with `default-features = false`); ships no binary (its only `[[bin]]` is a test fixture server) |
| `choreo-acp` | ACP (Agent Communication Protocol) bridge — translates JSON-RPC 2.0 over stdin/stdout into `choreo-proto` messages so ACP-compatible editors can drive sessions |
| `choreo-tui` | Full-screen terminal UI client (ratatui + crossterm) |
| `choreo-gui` | Desktop/Android/iOS GUI client (Slint 1.19 on the Skia renderer — no webview) |
| `choreo-im` | Instant messaging bridge (Telegram) |
| `choreo-client-core` | Shared parsing, markdown, image assembly, and daemon-message dispatch for UI clients |
| `choreo-markdown` | Markdown parser, HTML renderer (pulldown-cmark + ammonia), and a LaTeX-math → Unicode pretty-printer (`render_math_pretty`); a `$…$` / `$$…$$` span is only treated as math when it *looks* like math (it carries a variable or TeX command, or a math operator with no natural-language word), so prose and figures containing `$` stay literal text |

## Concepts

**Agent loop (harness).** The daemon drives a server-side loop that repeatedly
sends conversation history and available tools to the LLM, executes any tool
calls the model requests, appends the results, and loops until the model
produces a final answer, is cancelled, or hits an error (subject to the
daemon-wide iteration cap; 0 = unlimited). Each session keeps a responsive control thread and runs request work
in a separate worker thread. The client only sees `ToolCallStarted` /
`ToolCallFinished` lifecycle events, keeping it simple.

**Session / subsession.** A *session* is a persisted conversation with its own
message history, model, and working directory. Sessions form
a parent-child tree, support multiple concurrent client attachments, and survive
daemon restarts via an embedded `redb` database. A *subsession* is a child
session spawned by the `spawn_subsession` tool — it inherits the parent's
working directory and tool groups but **not its conversation**: it runs its own
full agent loop from the prompt it is given, independently, and returns its
output as the parent's tool result. Subsessions persist permanently.

**Tool.** A function the LLM can call to interact with the outside world (read
files, make HTTP requests, run git commands, classify PDFs and convert them to
Markdown, query blockchains, post to X, etc.). Tools implement the `Tool` trait
(name, group, description, JSON Schema, `fn execute`) and are registered in a
`ToolRegistry` at daemon startup.

**Vision input & images.** Choreographr decodes and normalizes images for both the
model (`read_image`) and the client UI (`display_image`): every raster format the
`image` crate decodes (PNG, JPEG, WebP, GIF, BMP, TIFF, TGA, DDS, ICO, PNM, HDR,
OpenEXR, Farbfeld, QOI) plus SVG (`resvg`) and HEIC/HEIF (`heifer`, pure Rust).
AVIF is gated behind the `avif` feature (`image/avif-native`/dav1d, a C library
that must be built; the feature is off by default), so a default/release build
needs no `libdav1d`. EXIF
orientation is baked in for raster sources (and applied for HEIC by the `heifer`
decoder, from the container's own rotate/mirror/crop transforms), so
phone/camera photos are not rotated. Colour is managed: every source reaches the
model and the terminal as sRGB, so a Display-P3 or AdobeRGB photo is not read as
if its numbers were sRGB (which reads noticeably desaturated). The two decode
paths own that conversion separately, matching how their decoders expose colour:
a raster's embedded ICC profile is converted with the pure-Rust `moxcms` engine —
only an RGB profile on an RGB buffer, at the buffer's own depth (a 16-bit source
stays 16-bit), with an sRGB-tagged image recognised and skipped rather than
converted to itself — while a HEIC is converted inside `heifer`'s decode, from the
container's embedded ICC profile or, when it carries none, its `nclx` colour
description. Colour is fail-soft on both paths: a profile that will not parse is
assumed sRGB so the decode still succeeds. The raster-decode and HEIC-decode
paths live in the shared `choreo-image` leaf crate, so the model and UI paths use
the same guarded decoders — a HEIC is bounded by the `heifer` decoder's own pixel
limit, enforced against the buffer it is about to allocate, so a container whose
declared geometry disagrees with its coded picture cannot defeat it, and a
declared-geometry pre-check rejects a hostile file before any decoding work
starts — and a caller that needs only an image's size (the `display_image` probe)
reads the header through the same guard instead of decoding the pixels, reporting
the extent the decode would produce (a quarter-turned Exif, or a container's own
rotate/crop, included).
`read_image` reads a file from disk,
normalizes it (resize to ≤2000px, re-encode to PNG/JPEG under a decompression-bomb
guard), and feeds it to a vision-capable model as image input on the next request.
An optional `region` argument (fractions of the image) reads just a sub-rectangle —
cropped from the decoded pixels, or rendered region-only for SVG — so a small crop
reaches the model at native resolution instead of the ≤2000px downscale, without
writing a cropped copy to disk.
The normalized bytes are
stored durably in the `session_attachments` DB table (kept out of the compressed
turn blob, so the source file can disappear without breaking later turns), and the
request builder attaches those stored bytes directly on every request — no re-read
or re-normalization. Each provider's wire format is supported (OpenAI chat
`image_url`, Responses `input_image`, Anthropic `image`, Google `inline_data`),
and a **vision gate** (`supports_vision` from the models.dev catalog, overridable
via the overlay) ensures images are never sent to a text-only model — they
degrade to a text placeholder instead. The vision image's bytes never ride the
session snapshots: a snapshot carries only the reference metadata (path, mime,
dimensions) and the client fetches the bytes **on demand** when it renders the
image. `display_image`, `generate_image`, and `retrieve_webpage` screenshots land
in `Turn::displayed_images` and persist in the same `session_attachments` table;
both kinds are delivered to clients on demand through one `GetImage` request the
daemon answers from the DB (the TUI fetches when it scrolls the image into view).
This lets the TUI show the user the exact normalized image the model saw — even
after the model-side decay gate stops re-attaching it to later requests.
Vision support is per-model: pick a vision-capable model (e.g.
`deepseek-v4-flash-vision-exp`) and call `read_image` with a path.

**Image generation and editing.** The `image` tool group (activated with
`load_tools image`) holds two tools. `generate_image` produces an image from a
text prompt; `edit_image` modifies one or more existing images according to a
text prompt (image-to-image). Each `edit_image` input is either a local file
path or a **session reference** to an image already in the conversation —
`@last` (the most recent image, e.g. one the user just shared or a previous
`generate_image`/`edit_image` produced), or `@display:<turn>:<index>` /
`@result:<turn>:<call_id>` for an explicit one. Both tools go through the
session's image-capable provider account — the OpenAI Images API, xAI's
`grok-imagine` Images API (OpenAI-protocol generation, but a JSON body on
`/images/edits` for editing), Google's Gemini image models (which generate and
edit through the `generateContent` API, with the input images sent as
`inlineData` parts of the request), and fal.ai in v1; the Zhipu/z.ai Images
backend is generation-only and Anthropic has no image backend. When no
explicit model is passed, the daemon picks among the
provider's catalog-verified *generation* models for `generate_image` and its
catalog-verified *edit-capable* models for `edit_image`, by priority
(gpt-image > imagen > gemini-image > flux > dall-e); edit capability is
overlay-only policy (models.dev carries no edit modality), and `edit_image`
fails closed when the resolved provider pins no edit-capable model. On
providers and models that support inpainting, `edit_image` also accepts an
optional `mask` (a PNG path whose **transparent** region is the area
regenerated; the opaque region is preserved). The
returned bytes are displayed, persisted, and fed back to the model exactly like
`display_image` images — so the model sees what it produced and can refine it
on the next turn.

**Tool group.** Tools are organized into groups (`core`, `git`, `shell`,
`content`, `image`, `x`, `vm`, `db`, `mcp`, `blockchain`). Only `core`, `git`, and
`shell` are active by default; the `content` group additionally becomes
available when the daemon is built with the `content` cargo feature (off by
default; opt in with `--features content`), and the `mcp` group is available in
a default build (opt out with `default-features = false`). The model can activate additional groups with
`load_tools` and deactivate them with
`unload_tools`. Groups are a discovery mechanism, not access control — the
RISC-V VM always has access to all tools.

**Skill.** A filesystem-based extension following the Agent Skills standard — a
`SKILL.md` file with YAML frontmatter (`name`, `description`) placed under
`.agents/skills/<name>/`. Skills are discovered from the global `~/.agents/skills/`
and, when the session has a working directory, the project-local `.agents/skills/`
walk; a project-local skill shadows a same-named global one. At session creation,
skill names and descriptions are listed in the system prompt. When the model calls
`load_skill`, the full instruction body is injected into the conversation
(progressive disclosure).

**Reasoning round-trip.** Reasoning text is both *displayed* in the TUI
(collapsible per-turn "Reasoning" section) and, for several providers, *sent
back* to the model on the next request — the tool-call loop otherwise fails
with a 400. The daemon captures the provider's reasoning payload verbatim at
the parse boundary (an opaque, provider-owned artifact), stores it on the turn,
and re-emits it per provider rules on the next request:

- **Anthropic** — thinking blocks (with encrypted `signature`) and
  `redacted_thinking` blocks are echoed back, complete and unmodified,
  alongside `tool_use` blocks (a missing or altered block is a 400).
- **DeepSeek / Kimi (OpenAI-compatible chat)** — `reasoning_content` is passed
  back on every assistant message when the model's catalog fact says the route
  *requires its presence*, which some gateways demand even for a call that
  produced no reasoning (the field then goes out empty). Presence is its own
  catalog fact, separate from which field a route wants: a route can declare a
  destination field without forcing it to appear on a message that has nothing
  to echo, and can require the key's presence without naming a destination (the
  chat default `reasoning_content` then goes out, empty). The declared field
  always wins over the field a response
  happened to stream the text in, because gateways exist that answer under
  `reasoning` while rejecting any history without `reasoning_content`. On any
  echo-capable chat provider, a turn recorded as reasoning-only (empty content,
  no tool calls) still echoes its same-model reasoning text so the history never
  ships a wholly empty assistant message (the "must not be empty" 400 that
  previously broke a mid-session model switch, e.g. deepseek → kimi); models
  pinned to "never replay" (e.g. Cerebras gpt-oss) and the Responses API are
  left to the flag-only diagnostic instead.
  A turn that produced no visible output at all — blank text, no tool calls, and
  no reasoning to replay — is dropped from the request instead of being sent
  empty; it stays in the transcript, but the model no longer receives a message
  every provider rejects.
- **OpenRouter / Kimi (structured `reasoning_details`)** — routes that declare
  the structured array (OpenRouter's resellers, Ollama Cloud, a few gateways)
  round-trip it as JSON rather than text. Consecutive text/summary entries of one
  stream slot (equal `index`, or an `index` absent on both) are merged at capture
  and encrypted entries stay
  discrete, while an unrecognised entry type is preserved verbatim and replayed
  unchanged — the upstream requires the returned sequence to match what the model
  produced, so nothing may be dropped; unrecognised entries contribute nothing to
  the display text. A delta that arrives double-encoded as a JSON string (some
  proxies do this) is decoded once and folds exactly like a real array; a value
  that is still not an array or object is ignored and logged by kind alone. The
  display text is derived from the text/summary entries
  when no scalar field streamed, and an encrypted-only turn still counts as
  output. The live display comes from one channel only — whichever channel
  produced a fragment first owns it for the rest of the turn, so a route that
  populates both does not show the same reasoning twice. The rule is symmetric
  (scalar-then-structured is as legal as structured-then-scalar), a chunk
  carrying both lets the structured entries claim first, and the losing channel
  is still captured for the artifact and as the display fallback. On replay the OpenRouter
  `reasoning.*` entries are sent back verbatim
  (index, format, signature intact) while bare Kimi-shaped entries are rebuilt
  without the stream-only `index`, and the array is the only reasoning field
  that message carries (no scalar mirror is invented beside it).
  A details route replays the array whenever there is one to replay
  and omits the key entirely when there is not (no unverified empty array is
  invented; the array is a destination, not a presence requirement), while a
  scalar payload that was observed on a structured route is replayed as one
  `reasoning.text` entry instead of being discarded. The payload is capped per
  turn, small because it is replayed on every later request of the tool loop
  (dropped and logged rather than failing the request), and the total replayed
  across a request is bounded separately in behaviour by that same number: the history is walked newest-first, the
  most recent turn's artifact always replays, and each older one replays only
  while the accepted bytes stay within the request budget. A turn over budget
  still goes out under the route's echo rules with the key present and its
  payload dropped, so a long tool loop never builds a body the provider rejects.
- **Gemini** — the encrypted thought-step `thoughtSignature` values are sent
  back (the summary text stays display-only).
- **OpenAI / xAI Responses** — reasoning continuity is chained across user
  turns via `previous_response_id` (the server retains the reasoning items in
  the chain; a fresh chained turn sends only the new user message, and opaque
  reasoning items are re-emitted into `input` on non-chained conversions). The
  **ChatGPT/Codex** provider is the stateless exception: its backend keeps no
  transcript and honours no chain, so the request asks for
  `include: ["reasoning.encrypted_content"]` and every captured reasoning item
  (encrypted payload included) is replayed into `input` on the next turn
  instead.

Display-only reasoning (providers/fields that expose no reusable payload) is
never replayed. Artifacts are model-bound: after a mid-session model switch
(`/model`), old turns' reasoning is **not** replayed — a turn produced under
the previous model never has its payload sent to the new one.

## Configuration

The daemon reads config from `~/.config/choreographr/config.toml` (all fields
optional):

```toml
max_turns = 0      # daemon-wide tool-loop budget; 0 = unlimited (default)

[context]
context_file_names = ["AGENTS.md", "CLAUDE.md"]
context_file_max_bytes = 32768
disable_claude_code_prompt = false

[cache_warming]              # prompt-cache warming — off by default (see below)
mode = "off"                 # off | streaming (warm the cache while a tool call blocks)
min_prefix_tokens = 32000    # `tokens`-metered gate: minimum cacheable prefix, in tokens
min_expected_savings = 0.05  # `payg`-metered gate: minimum USD saved per ping
```

> **Note:** Provider-level settings (`base_url`, `streaming`, `retry_*`,
> timeouts, endpoint paths, request format, etc.) have moved to per-account
> overrides in `accounts.toml`. They are no longer read from `config.toml`.

**Prompt-cache warming (off by default).** A warm ping re-sends the last
request with a 1-token output cap to refresh the provider's prompt cache before
its TTL expires, so the next real turn reads the prefix from cache instead of
re-writing it. Whether that pays off depends on how the account is billed, so a
per-account `meter` gates it:

| `meter` | Warms when |
|---|---|
| `payg` | the expected dollar saving clears `min_expected_savings` |
| `tokens` | the cacheable prefix is at least `min_prefix_tokens` |
| `requests` | never — a ping burns request budget and saves none |
| `flat` | never — an unmetered plan saves nothing |
| `unknown` | never (the default) — we do not guess |

The dollar gate is only meaningful under pay-as-you-go; under a monthly or
request-metered plan the binding resource is quota, not dollars, so a ping
actively *costs*. Set `mode = "streaming"` (globally in `[cache_warming]`, or
per account) and a `meter` to opt in. When enabled, the agent loop spawns a
per-request warmer thread that fires while a tool call is blocking — a single
non-streaming, non-retrying re-send of the just-sent request, bounded to one
output token (or `max_tokens: 0` on Anthropic, its documented cache pre-warm),
that never enters the session transcript or turn state. It is observable through
the `choreo_cache_warm_attempts_total` and `choreo_cache_warm_skips_total{reason}`
metrics and the daemon `tracing` logs (no session event is emitted).

Credentials are encrypted per-credential with the daemon's keystore X25519
public key (derived from the client-held unlock key) and stored in the `redb`
database. Each daemon's keystore is bound to one unlock key held client-side;
the binding is created once via the `BindKeystore` wire path (TOFU-once), and
the legacy raw `identity.pk` file is an unlock-verification fallback that is
copied into `known_servers.toml` on first use (never deleted, never binds).

The socket path defaults to `$XDG_RUNTIME_DIR/choreographr.sock` (or
`<temp dir>/choreographr-<uid>/choreographr.sock` when no runtime dir is
available; override with `CHOREOGRAPHR_SOCKET_PATH`). Because the local socket
is the fully-trusted domain, it is created `0600` inside a directory only your
user can enter, and on Linux the daemon also rejects any peer whose uid is not
its own. The database path defaults to
`~/.local/share/choreographr/state.redb` (override with `CHOREOGRAPHR_DB_PATH`);
the data directory is created owner-only (`0700`) and the database file is
chmod'd `0600` on every open, so other local users cannot read your transcripts
or tool output. Turn history (conversation text, tool output, reasoning) is stored
zstd-compressed in the `session_turns` table (schema 2, pure-Rust codec); on
the first startup after upgrade the daemon re-encodes existing turns and keeps
a `state.redb.bak-v1` backup (also `0600`).

`CHOREOGRAPHR_MAX_TURNS` overrides the `max_turns` setting from `config.toml`
(resolution chain: `CHOREOGRAPHR_MAX_TURNS` → `config.toml` → default 0; `0` =
unlimited — the agent loop runs until the model produces a final answer, is
cancelled, or hits an error). This is a daemon-wide cap; individual sessions no
longer carry their own `max_turns`.

### Base directory

`--base-dir <PATH>` (on every binary — `choreographr`, `choreo-tui`,
`choreo-gui`, `choreo-acp`, `choreo-im` — and equivalent to exporting
`CHOREOGRAPHR_BASE_DIR`) relocates the whole instance under one root instead of
the platform defaults:

```text
{base}/config/   config.toml, accounts.toml, mcp.json, trust.toml,
                 models-overlay.toml, authorized_clients.toml,
                 identity.pk, transport.sec, known_servers.toml
{base}/data/     state.redb, catalog.bin
{base}/run/      choreographr.sock
{base}/log/      <binary>.log
```

(The default layout is the XDG split — `$XDG_CONFIG_HOME/choreographr`,
`$XDG_DATA_HOME/choreographr`, the socket in `$XDG_RUNTIME_DIR`, logs in
`$XDG_STATE_HOME/choreographr`; a base adds no `choreographr` segment because its
parent is already app-private.)

It is **opt-in**: with no `--base-dir` (and no `CHOREOGRAPHR_BASE_DIR`) every
path resolves exactly as before, so existing installs are unaffected.
`CHOREOGRAPHR_DB_PATH` and `CHOREOGRAPHR_SOCKET_PATH` still win over the base
for their one file.

To relocate an existing install, run `choreographr migrate --base-dir <PATH>`
(copies config + data; `--move` moves instead, `--dry-run` previews, `--force`
merges into a non-empty destination). Because the keystore files are copied
verbatim, the server identity is preserved — clients keep their pinned server
key and do not need to re-pair.

### Accounts

Accounts are configured via `~/.config/choreographr/accounts.toml`. Account
names must be lowercase alphanumeric with hyphens or underscores (`[a-z0-9_-]`).
Each session may have its own account, set via `/account <name>`; there is no
global default account. The file is watched and **reloads automatically** when
edited externally (the daemon re-reads, applies the change, drops cached
providers for accounts that disappeared and rebuilds them for ones whose config
changed, and pushes the fresh list to connected clients); the daemon's own
`/add-key` writes are detected and ignored as no-ops.

An account authenticates with an API key (`/add-key <account> <key>`), or — for
a provider whose catalog entry carries an OAuth profile, such as `chatgpt` —
with an OAuth sign-in (`/login <account>`, alias `/add-oauth`; add `--device`
for the headless device-code flow). An account holds **one** credential, so
signing in replaces an existing key for that account (and vice versa). The
durable grant (refresh token + client registration + identity claim) is
encrypted at rest in the keystore; the short-lived access token lives in daemon
memory only, is refreshed and rotated transparently as it expires (a proactive
buffer refresh, and a force-once refresh on a `401`), and a terminal rejection
surfaces a re-login notice.

```toml
[[account]]
name = "main"
provider = "openai"
prompt_cache_affinity = true   # force the per-session cache-affinity body field on/off
                               # (omitted = follow the provider catalog's capability;
                               # a stateless Responses backend never receives one)

[[account]]
name = "claude"
provider = "anthropic"
meter = "payg"                 # billing meter for the warm gate: payg|tokens|requests|flat|unknown
cache_warming = "streaming"    # override the global [cache_warming] mode

[[account]]
name = "gemini"
provider = "google"

[[account]]
name = "local"
provider = "ollama"
base_url = "http://localhost:11434/v1"
streaming = false
retry_max_attempts = 3
```

Supported providers: all entries in the provider catalog — 208 across three
wire protocols (OpenAI-compatible, Anthropic Messages, Google Generative AI).
The catalog is a two-layer pipeline in `choreo-ai-protocols/catalog/`: a
**models.dev snapshot** (`models.dev.json`, a *local, gitignored* file that
`catalog-gen` fetches from models.dev when absent, normalized into the
embedded postcard blob `catalog.bin` — the only committed catalog data file)
supplies provider/model *facts* (context windows, reasoning support and
levels, the Responses-API flag, per-model token prices), and a bundled
**`models-overlay.toml`** policy layer
supplies everything models.dev can't express — wire-protocol selection,
endpoint policy, per-model passback exceptions, the prompt-cache TTL policy
(`prompt_cache_short`/`prompt_cache_long`), the per-session cache-affinity
dialect (`cache_affinity`) and the per-model extended-retention spelling
(`cache_retention`), request-body compression
(`request_compression = "gzip"`/`"zstd"`, opt-in since the server must
decompress), and
the local/niche providers
models.dev doesn't cover (ollama, kimi-code, custom-*, …). Highlights: OpenAI,
Anthropic, Google Gemini, Mistral, DeepSeek, xAI Grok, Groq, Together AI,
OpenRouter, Hugging Face, GitHub Copilot, NVIDIA NIM, Cerebras, Fireworks AI,
Alibaba (Qwen), Moonshot AI (Kimi), Perplexity, Z.AI, Xiaomi MiMo, Qwen Token
Plan, Vercel AI Gateway, OpenCode Zen/Go, Kimi Code, Ollama (local/cloud), LM
Studio, and many regional/niche gateways. See the `catalog/` directory for the
full list. Each provider ships sensible defaults (base URL, default model) —
override any field per-account:

**Runtime refresh & user overlay.** At startup the daemon loads the base from
the cache at `$XDG_DATA_HOME/choreographr/catalog.bin` (falling back to the
embedded blob) and revalidates it against models.dev with an etag conditional
GET on a background thread (304 → keep, 200 → normalize, swap, and persist the
cache). **Refresh pacing is a 25 h attempt cooldown**: the daemon attempts a
fetch at most once per 25 h regardless of the last outcome (200/304/failure),
anchored on a wall-clock attempt timestamp persisted in the daemon DB
(`catalog_state`), recorded BEFORE each fetch — so the cadence survives
restarts, a crash mid-fetch cannot re-trigger an immediate re-fetch, and each
daemon's fetch time drifts +1 h/day to spread load across the daily cycle.
The startup fetch is **gated**: it runs immediately iff there is no valid
cache, no recorded attempt, or the attempt is stale; otherwise the daemon
skips the network hit and arms the revalidation timer for the remaining time
(`/refresh-models` bypasses the cooldown anytime). The models.dev **etag also
lives in the DB**, written only after the cache bin is on disk (crash-safe
ordering; a missing cache never sends `If-None-Match`). A **user overlay** at
`$XDG_CONFIG_HOME/choreographr/models-overlay.toml` is merged on top of the
bundled overlay with the same schema — provider scalars (`protocol`,
`base_url`, `max_tokens_field`, `default_model`, `display_name`,
`prompt_cache_short`, `prompt_cache_long`, `request_compression`,
`cache_affinity`) and per-model
entries (`[provider.<slug>.models."<model>"]` with `context_window`,
`reasoning_supported`, `reasoning_levels`, `responses`, `reasoning_passback`,
`prompt_cache_short`, `prompt_cache_long`, `cache_retention`),
plus wholesale provider definitions for anything models.dev doesn't list. The
file is watched (via a shared config-file watcher, together with
`accounts.toml` and the ACL file) and reloads automatically on change (deleting it falls back to
the bundled overlay; the config dir is created at startup so the watch installs
even on a fresh system);
`/refresh-models [--force]` re-fetches the upstream catalog on demand and also
re-reads the user overlay (a burst of requests is coalesced into one fetch;
each requester's status reflects its own `--force` flag).

| Field | Description |
|---|---|
| `base_url` | API base URL |
| `streaming` | Enable/disable streaming responses |
| `stream_options` | Include usage in stream |
| `retry_max_attempts` | Max retry count on transient errors |
| `retry_initial_backoff_ms` | Initial backoff between retries (ms); must not exceed `retry_max_backoff_ms`. Capped at 3,600,000 ms (1 h) like the max — an over-ceiling value is rejected when the accounts file loads and at `accounts add`, and the library clamps it with a warning for programmatic configs |
| `retry_max_backoff_ms` | Max backoff between retries (ms). This is the Retry-After budget: a 429/503 whose `Retry-After` exceeds it fails immediately instead of retrying (see below). Capped at 3,600,000 ms (1 h) — an over-ceiling value is rejected when the accounts file loads and at `accounts add`, and the library clamps it with a one-time warning (per distinct value) for programmatic configs |
| `connect_timeout_secs` | TCP connect timeout |
| `request_timeout_secs` | HTTP request timeout |
| `total_timeout_secs` | Wall-clock deadline for a single request attempt including the streaming body (default 3600s; 0 disables). Complements `request_timeout_secs` (idle/no-progress): armed before the request is sent and re-armed on each retry, so one attempt's budget spans DNS → connect → headers → body (ureq's `timeout_global` bounds it from DNS through the first body byte, and the SSE consumer enforces the same deadline with an exact timer, so it fires even when keep-alive bytes trickle in). Expiry surfaces as a dedicated `deadline_exceeded` error. Each retry restarts the deadline, so retries + backoff can exceed it in aggregate. |
| `model_list_path` | Custom models list endpoint path |
| `responses_path` | Custom responses endpoint path |
| `chat_completions_path` | Custom chat completions endpoint path |
| `default_request_format` | Request format: `"chat_completions"` or `"responses"` |
| `chat_completions_max_tokens` | Default max tokens for chat completions |
| `model_max_tokens` | Per-model max token caps |
| `chat_completions_max_tokens_field` | Token field: `"max_tokens"` or `"max_completion_tokens"` |
| `model_max_tokens_fields` | Per-model token field overrides |
| `responses_max_output_tokens` | Default max output tokens for Responses API |
| `model_responses_max_output_tokens` | Per-model max output tokens for Responses API |
| — *(all token limits above)* | Clamped down to the catalog's per-model `max_output_tokens` fact (`lookup_max_output_tokens`) when the lookup resolves and the request exceeds it; a lower request is never raised, and unknown models / `0` = unknown pass through untouched |
| `programmatic_tool_calling` | Enable programmatic tool calling (Responses API, gpt-5.6+) |
| `context_window` | Default context window for all models (overrides catalog defaults) |
| `model_context_windows` | Per-model context window overrides (e.g. `{"gpt-4.1-nano": 1048576}`) |

> **Transient gateway 400s.** On the opencode.ai zen/go gateway, a `400` that
> carries the gateway's own message-content rejection (`Message content must
> contain text` / `… supports text content only`) or its opaque model-only stub
> is resent up to two more times: the gateway enforces that content check on only
> some routes, so the identical request bytes can be rejected once and accepted
> on a retry. No other provider's `400` is retried, the extra attempts are
> independent of the per-send budget, and `retry_max_attempts = 1` disables it.

The Responses API is fully supported — including tool use, streaming, reasoning
effort slugs (mapped to the `reasoning_effort` wire field), multi-turn chaining
via `previous_response_id`, and **programmatic tool calling** (gpt-5.6+
models). With `default_request_format = "responses"`, system messages go into
the `input` array and tool results into `function_call_output` input items.
Programmatic tool calling auto-enables for gpt-5.6 models using the Responses
API; set `programmatic_tool_calling = true` to override.

Sessions can be created and browsed while the daemon is locked — credentials
are only required when running prompts.

### MCP servers

MCP (Model Context Protocol) servers are configured in **two tiers**:

- **Daemon tier** — `$XDG_CONFIG_HOME/choreographr/mcp.json`. Visible to every
  session and trusted unconditionally (you wrote it). The daemon connects its
  shared servers at startup and registers their tools.
- **Project tier** — a `.mcp.json` at the **project root**, found by walking UP
  from a session's working directory to the git root (the first `.mcp.json`
  wins). Visible only to that session's project: a session sees the daemon-tier
  servers plus its own project's servers, and a project server of the same slug
  replaces the daemon-tier one for that session (only when that project server
  actually connects; a project entry that fails to connect leaves the daemon-tier
  server in place, and an UNTRUSTED project never suppresses a daemon-tier
  `shared = false` server). No project tier without a working directory.

A project's `.mcp.json` travels with a checkout you may not have written, so its
servers (and any `${VAR}` expansion they request) are **gated behind trust**: it
is read so `/mcp status` can report what is ignored, but never spawned or
expanded until you trust the root with `/mcp trust` (see the slash commands
below). Trust is whole-project, keyed on the exact project root, and stored in
`$XDG_CONFIG_HOME/choreographr/trust.toml`.

Each entry is a named server under `mcpServers`; a stdio server sets `command`
(plus optional `args`/`env`/`cwd`) and a remote server sets `url` (plus optional
`headers`). Discovered tools are exposed to the model under an `mcp/<slug>`
group. A running daemon (the `mcp` feature is on by default) connects the
enabled servers at startup and registers their tools.

Per-server keys (all optional except `command`/`url`): `enabled`, `transport`
(`auto`/`stdio`/`http`), `protocol` (`auto`/`legacy`/`modern`), `timeout`
(seconds), `maxConcurrentCalls`, `maxRestarts` (consecutive transport-rebuild
attempts before the server is left alone until its next call; `0` disables
automatic reconnect), `disabledTools` (tool names to hide), `shared` (default
`true`; `false` gives a stateful server a private connection per session that
uses it instead of one pooled connection), and — for a stdio
server — `cwd` (a leading `~` is expanded). `${VAR}` references in
`env`/`headers` values are expanded from the environment (a project's values
are expanded only when its root is trusted). A stdio server inherits the
daemon's environment with the code-injection variables (`LD_*`, `DYLD_*`,
`PYTHONPATH`, `PERL5LIB`, `RUBYLIB`) stripped — so do not rely on the daemon's
environment to carry secrets to a server; set what it needs via that server's
`env`. Each stdio server's
`stderr` is captured into a per-server log file (`mcp-<slug>.log` under the
log/state directory, capped at 2 MiB, created owner-only on Unix).

A remote server that needs credentials uses a static token in `headers`:

```json
{
  "mcpServers": {
    "docs": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${DOCS_TOKEN}" }
    }
  }
}
```

**OAuth.** A remote server that requires an interactive OAuth sign-in declares
an `oauth` block (all fields optional: `clientId` for an authorization server
with no dynamic client registration,
`callbackPort`, `scopes`, `authorizationServer` to name the authorization
server explicitly when it is not reachable through the resource's well-known
paths, and `clientSecretEnv`, which names an **environment variable** holding a
confidential client's secret) — never a literal `clientSecret`, which a
confidential client reads from the environment, not a repo-controlled config
file:

```json
{
  "mcpServers": {
    "docs": {
      "url": "https://example.com/mcp",
      "oauth": { "scopes": ["mcp.read"] }
    }
  }
}
```

A confidential-client server (one whose authorization server requires client
authentication, e.g. Shopify Customer Accounts) names its secret's environment
variable, so the secret itself never lands in the file. Both the endpoint and
the authorization server are per-tenant, so read them from the store's own
discovery documents instead of guessing them:

```terminal
# The MCP endpoint (`mcp_api`) for this store:
curl -s https://<store-domain>/.well-known/customer-account-api
# The authorization-server issuer (`issuer`, https://shopify.com/authentication/<shop-id>)
# and the endpoints it serves:
curl -s https://<store-domain>/.well-known/openid-configuration
```

```json
{
  "mcpServers": {
    "shopify": {
      "url": "<mcp_api>",
      "oauth": {
        "clientId": "<app-client-id>",
        "authorizationServer": "https://shopify.com/authentication/<shop-id>",
        "clientSecretEnv": "SHOPIFY_MCP_SECRET",
        "scopes": ["customer-account-mcp-api:full"]
      }
    }
  }
}
```

The client is a Shopify app with customer authentication enabled, a redirect URI
of `http://127.0.0.1:1455/auth/callback`, the `customer-account-mcp-api:full`
scope granted and the store's protected customer data access approved; its
secret goes in the environment variable, never the file. `authorizationServer`
names the issuer explicitly because `mcp_api` is not always served from it: a
custom-domain store's `mcp_api` is on its `accounts.` host (whose RFC 9728
metadata resolves the issuer on its own), while a `myshopify.com` store's is on
`https://shopify.com/<shop-id>/…`, where the well-known paths carry no metadata
and the override is what discovery follows. `scopes` is worth setting here for
the other direction: with no configured scopes the request asks for every scope
the authorization server advertises, which for Shopify includes `openid` and the
UCP scopes alongside the MCP one.

`mcp login <slug>` runs a PKCE sign-in: it discovers the authorization server
(an unauthenticated request's `WWW-Authenticate` challenge names the
protected-resource metadata URL; failing that, RFC 9728 protected-resource
metadata → RFC 8414 or OpenID Connect Discovery, including the appended
`{issuer}/.well-known/openid-configuration` form; or the explicit
`authorizationServer` when set), registers a client
dynamically when no `clientId` is configured, and drives a loopback callback
(with a paste-URL fallback for a headless/remote host — there is no device-code
flow here). A confidential client's secret is sent at the token endpoint —
HTTP Basic, or `client_secret_post` when the server advertises only that — and
stored in the grant, so connect-time refresh
re-authenticates the token endpoint; the authorization response's `iss` is
validated against the discovered issuer (with the shared tolerant comparison, so
a trailing-slash difference is accepted) when the server advertises RFC 9207
support. The durable grant is stored in the same encrypted keystore as
provider credentials, keyed by the server's target (`mcp:<slug>|<target-hash>`) so
a same-slug server on a different endpoint keeps its own credential; `mcp logout
<slug>` removes it. A completed sign-in reconnects the server automatically —
the daemon brings it up once the grant is stored, the same rebuild `/mcp
logout` performs — so no manual `/mcp reconnect` is needed; the server's tools
then appear under its `mcp/<slug>` group. A daemon that starts locked connects
its MCP servers before the keystore unlocks, so a signed-in server that 401s
at startup is reconnected once the keystore unlocks — a restart needs no
manual `/mcp reconnect` either. A project server's `oauth` block is
repo-controlled, so sign-in for it refuses while the project root is untrusted,
and a stored grant whose issuer or resource no longer matches the configured
server is treated as absent (fail-closed) and surfaces a re-login. Token refresh
at connect is owned by the `rmcp` client's authorization manager: when the
stored grant carries a refresh token, the connect refreshes the access token
proactively (the adapter presents the durable refresh token as an
already-expired grant, so the refresh happens up front rather than relying on the
server challenging an empty bearer — GitHub answers that with a `400`, not the
`401` a challenge-triggered refresh needs). A server whose
authorization server issues **no refresh token** (e.g. GitHub's remote MCP via an
OAuth App) is still usable: the long-lived access token it returns is stored in
the grant — the one case the access token is persisted — so the server connects
and survives a daemon restart. A server that
requires authorization and has neither a static token nor a completed sign-in
fails with a clear, actionable error naming both paths rather than a raw
status string.

Manage servers from the command line:

```
choreographr mcp list                              # list configured servers (offline)
choreographr mcp add docs --command npx --args -y @modelcontextprotocol/server-docs
choreographr mcp remove docs
choreographr mcp reconnect docs                    # rebuild one server on a running daemon
choreographr mcp reload                            # re-read the config on a running daemon
```

`list`/`add`/`remove` edit the daemon-tier `mcp.json` directly (no daemon
needed; `add` refuses to overwrite an existing slug unless `--force`), while
`reconnect`/`reload` talk to a running daemon over its local socket. The in-TUI
`/mcp` command shows the live state of every server visible to the attached
session (daemon + project tiers, tagged), plus the project-root trust state;
`/mcp reconnect <slug>` rebuilds every connection with that slug (a daemon
shared server, a project-shared one, or a per-session `shared = false` server)
and `/mcp reload` reconciles the session's project `.mcp.json` AND any changed
or removed daemon per-session `shared = false` server (the daemon-tier `mcp.json`
and `trust.toml` hot-reload via the config watcher) without a daemon restart. A
working-directory change WITHIN the same trusted project reuses that project's
live connections rather than reconnecting them (and cancels nothing).

## Slash commands

In `choreo-tui`:

Typing a line that names a command opens the **inline command palette** — a
keyboard-only overlay (it floats above the input box, never covering the input
or the status bar) listing every command. The `/` stays in the input exactly as
you typed it, so the line reads `/model` or `/model gpt-4o`; deleting the `/`
closes the palette and returns to a plain prompt. While the palette is shown,
`↑`/`↓` move the highlight, `Tab` completes the highlighted command's name into
the input (a trailing space is added) and keeps the palette open, **`Enter`
runs the command**, and `Esc` discards the line without cancelling anything.

A line is a command only when it starts with `/` **and** its first word carries
no path separator, so **a file dropped onto the terminal stays a prompt**: the
drop pastes the file's absolute path (`/home/me/notes.md`) into the composer as
ordinary text, no palette appears, and `Enter` sends it to the model — so you
can write "/home/me/notes.md summarise this" or just drop the file and press
`Enter` to ask about it. A mistyped command name (no separator) still reports
`unknown command: …` rather than being sent as a prompt.

- `/ping` — health check
- `/help` — open the keyboard-shortcut **Help modal** (same as `Alt+H`)
- `/model` — open the model selector picker
- `/model <name>` — set the session's model directly
- `/refresh-models [--force]` — re-fetch the models.dev catalog (conditional GET against the cached etag; 304 → "models up to date"); `--force` bypasses the etag so the server must return a fresh catalog. Also re-reads the user overlay. The daemon fetches on a background thread and replies with provider/model counts; a burst of `/refresh-models` requests is coalesced into a single fetch (each requester's status reflects its own `--force` flag, and a 304 reply is ordered after any queued overlay reload so the counts are current).
- `/mcp` — show the state of every MCP server visible to the attached session (daemon + project tiers, tagged by tier): slug, transport, target, connected state, tool count, or the last error — plus the session's project root, whether it is trusted, and any (untrusted) project servers being ignored. Offline management (add/remove/list) is done with the `choreographr mcp` CLI (see below)
- `/mcp reconnect <slug>` — rebuild every connection with that slug on the running daemon (a daemon shared server, a project-shared one, or a per-session `shared = false` server) and refresh its tools
- `/mcp reload` — reconcile the ACTIVE session's project `.mcp.json` on the running daemon AND any changed or removed daemon per-session `shared = false` server (the daemon-tier `mcp.json` and `trust.toml` hot-reload automatically) — connect added servers, disconnect removed ones, rebuild changed ones, and re-resolve the affected sessions' overlays — then refresh the tool catalogue, all without a daemon restart
- `/mcp trust` — trust the active session's project MCP root (the directory of its nearest `.mcp.json`); its servers are connected and their `${VAR}` values expanded
- `/mcp untrust` — revoke trust for that root; its project servers stop (their connections are dropped)
- `/mcp trust list` — list the trusted project roots
- `/new [title]` — create a new session and switch this client to it (the top-level shortcut for `/session new`)
- `/session` — open the interactive session manager
- `/session list` — list all sessions
- `/session new [title]` — create a new session and switch this client to it
- `/session switch <id>` — switch to a different session
- `/session info <id>` — show info for a specific session
- `/cancel <request-id>` — cancel a running request
- `/unlock` — unlock the daemon using the stored per-daemon unlock key (falls back to the legacy raw `identity.pk` file, which is copied into `known_servers.toml`)
- `/unlock <base64 unlock-key>` — unlock with the given 32-byte key (base64); it is recorded into `known_servers.toml` only after the daemon confirms the unlock. There is no `/bind-key` command — a fresh (unbound) daemon is auto-bound on connect with a newly generated key
- `/lock` — lock the daemon, clearing credentials from memory
- `/add-key <service> <api_key>` — add an API key credential (service name must be `[a-z0-9_-]`)
- `/add-x <service> <api_key> <api_key_secret> <access_token> <access_token_secret> <bearer_or_->_` — add an X credential (service name must be `[a-z0-9_-]`)
- `/acl add <base64-pubkey>` — enroll a new client's transport public key in the daemon's ACL (local/Unix-socket connections only; takes effect immediately via the ACL hot-reload)
- `/remove-key <service>` — remove a credential
- `/account` — open the AI provider accounts page
- `/account list` — list configured AI provider accounts
- `/account remove <name>` — remove an AI provider account
- `/account <name>` — set the session's AI provider account
- `/login <account>` — sign in to an existing account's provider with OAuth (alias `/add-oauth`). Opens the provider's consent screen in a browser via a loopback callback; pass `--device` for the headless device-code flow on a remote/SSH host. Stores the grant in the keystore exactly like an API key (and, like a key, stages the account for a session that has none — see the first-run steps above)
- `Alt+A` — open the AI provider accounts page (list accounts; `Enter` starts choosing that account for the active session — its model picker and reasoning dialog follow, and nothing is written until both are chosen, so `Esc` at any point cancels and leaves the session as it was; re-selecting the account the session already uses does nothing. `r` removes, `c` opens the API-key modal, `n` starts the new-account wizard; a click on an account row does the same as selecting it and pressing `Enter`, and the mouse wheel scrolls the highlight)
- `Alt+S` — open the session manager page (list sessions; `j`/`k` or the mouse wheel navigate, `Enter` attaches to the highlighted session and returns to chat, `i` opens details, `n` creates a new session and switches this client to it, `d` deletes, `p` pins/unpins the highlighted session, `a` archives it, `Tab` toggles between the live session list and the archived list (`a` unarchives on the archived list); a click on a session row does the same as selecting it and pressing `Enter`, and `Esc` returns to chat). Pinned sessions sort to the top of both lists; archiving a session moves it out of the live list and into the archived list. The pin/archive keys only *ask* the daemon — the change is applied when the daemon broadcasts the new flag state, and a failure is shown on the page
- New-account wizard (`n` on the accounts page) — centered modal windows: a **searchable provider picker** (type to filter by provider name, `↑`/`↓`/`PgUp`/`PgDn` or the mouse wheel navigate, `Enter` or a click on a row picks — the list is alphabetical), then a separate **slug modal** (enter the account's unique name, e.g. `/account <slug>`); `Enter` creates the account and jumps straight to the **API-key modal**
- `/reasoning` — cycle the reasoning effort for the attached session's model
- `/reasoning list` — list the available reasoning effort slugs
- `/reasoning <slug>` — set reasoning effort (e.g. `off`, `low`, `medium`, `high`, `on`, `xhigh`, `max`; available values depend on the model)
- `/reasoning-toggle` — flip the session's reasoning visibility between *expanded* and *collapsed* (same as `Alt+Shift+R`, below)
- `Alt+R` — cycle reasoning effort through available slugs for the attached session's model (status message states: model reports no effort levels → "model does not support reasoning"; no model selected → "no model selected — pick one with Alt+M"; model selected but capability not yet reported → "reasoning capability not yet available")
- `Alt+Shift+R` / `/reasoning-toggle` — flip the **bulk reasoning visibility** for the attached session. Reasoning sections are collapsible individually by clicking their `▶ Reasoning` header, in either mode; this chord is the whole-transcript switch. It has two states and the decision comes from what is on screen: if any turn is showing its reasoning it switches to **collapsed** (every body hidden, including a block that is still streaming, so a collapse-all transcript never grows while the model thinks); if every turn is already collapsed it switches to **expanded**, which re-applies the per-turn default rather than forcing every body open — a turn that already has a response stays collapsed (its answer is the primary content), a still-streaming turn shows its reasoning live, and a turn whose answer starts while it is expanded collapses itself at that moment. Pressing it drops the individual header-click preferences, since it is a statement about the whole transcript; clicks made afterwards override single turns again. Shift is a real modifier in a chord, so `Alt+Shift+R` and `Alt+R` are two different commands on both kitty-protocol and legacy terminals (a legacy terminal sends the shifted glyph, `ESC R`, and the client reads the shift from its case — the one casualty is Caps Lock, which those terminals cannot tell from Shift). The mode is per session, held in memory only: it survives switching sessions but resets when the client restarts
- `Alt+M` — open the model selector: list models available on the attached session's account (alphabetical, case-insensitively by id), type to filter, `↑`/`↓`/`PgUp`/`PgDn` or the mouse wheel to navigate, click a row or press Enter to select, Esc to dismiss. The list paints instantly from the daemon's cache or the local catalog's curated ids for the account's provider, and refreshes in place when the live fetch lands, keeping the row you are on; while it is a stand-in rather than the account's live list the footer says `provisional: live models not fetched yet`, and when the account has nothing cached or seedable yet it says `Fetching this account's model list…` until the daemon pushes the list (or the fetch's error, shown inline). During the first-run account setup the same picker opens by itself for the account being staged — there Enter only stages the model (the session is written once, at the end of the choice) and Esc cancels the setup
- `Alt+Up` / `Alt+Down` — undo / redo one undo batch (same as `/undo` and `/redo`; both require an idle session)
- `Alt+H` / `/help` — open the keyboard-shortcut **Help modal**: a centered overlay grouping the turn-control, navigation, editing, and command chords. Command chords are read from the same shortcut table the client dispatches on, so the page can never advertise a key the client does not bind. The popup grows to its content and, when it is taller than the terminal, `↑`/`↓`/`PgUp`/`PgDn` scroll it. `Esc` or `Alt+H` closes it; nothing behind it takes input while it is open
- `Alt+T` / `/terminal` — open the read-only **Terminal page**: the terminal the client launched in (identity, version, platform, host layer, negotiated image protocol), a checklist of the seven escape-sequence features it checked (`supported` / `not supported` / `unknown` — an unasserted capability is never reported as unsupported), and how to close any gap: the macOS Option-as-Meta setting for the detected terminal, the tmux forwarding lines, or a note that a workspace manager owns the pane. The popup grows to its content and, when it is taller than the terminal, `↑`/`↓`/`PgUp`/`PgDn` scroll it. `Esc` or `Alt+T` closes it; nothing behind it takes input while it is open
- `Alt+Q` — quit the client from any page or open modal (same as `/quit`)
- `Ctrl+Backspace` — clear the draft prompt in the input box (empties the whole draft wherever the cursor sits; `Ctrl+W` deletes the previous word and `Ctrl+U` clears only up to the cursor; inert while browsing prompt history with `↑`, where it can neither clear nor detach the recalled entry)
- **Readline / emacs editing keys** — the prompt honours the shell's readline bindings. Movement: `Ctrl+A`/`Ctrl+E` (start/end of the logical line), `Ctrl+B`/`Ctrl+F` (one char), `Alt+B`/`Alt+F` (one word), `Home`/`End` (line edges), `Ctrl+Home`/`Ctrl+End` (buffer edges). Killing/editing: `Ctrl+D` (delete char), `Ctrl+H`/`Backspace` (delete char back), `Ctrl+K` (kill to end of line), `Ctrl+T` (transpose), `Ctrl+W` (kill word back), `Alt+D` (kill word forward), `Alt+Backspace` (kill word back), `Ctrl+U` (kill to line start). History: `Ctrl+P`/`Ctrl+N` (previous/next prompt, the same as `↑`/`↓`). Every app *command* lives on an `Alt+` (or `Alt+Shift+`) chord (above), so these `Ctrl+`/`Alt` editing chords are free. The editing chords themselves stay shift-insensitive — `Ctrl+Shift+D` is still `Ctrl+D` — because a legacy terminal cannot express that difference for a control chord
- Mouse select-to-copy — drag to select text in the history pane; on release it is copied to the system clipboard automatically (via the OSC 52 escape sequence, so it works in kitty/wezterm/ghostty/alacritty ≥0.13/Windows Terminal and over SSH/tmux, and is a silent no-op in terminals without OSC 52 support such as macOS Terminal.app), and the status line reports "Selection copied to clipboard.". Only the message text is selected — the box chrome around turns (the `┃` gutter, padding, and trailing fill) is excluded from both the highlight and the copy. Wrapped text is copied *unwrapped*: rows the renderer folded onto separate lines because the pane is narrow are re-joined into the original text (paragraph wraps regain their single space, verbatim tool output is reproduced byte-for-byte), while real line/paragraph breaks — and the blank spacer rows the renderer leaves between blocks — stay newlines, so copying a heading and its paragraph keeps the blank line between them. Selections over 1 MiB are refused with a "too large to copy" status — a UI-loop latency guard, not a terminal limit, since the escape bytes for that much text run to several megabytes written between two frames (and many terminals cap or drop an oversized OSC 52 paste anyway). Selection starts only on plain text — clicking a reasoning/tool-result header still toggles it, a plain click without a drag copies nothing, and scrolling mid-selection — by wheel or because new content streams in — keeps the starting point pinned to the text while the selection tracks the cursor
- Terminal window title and program status — the client sets the terminal's window/tab title (OSC 2) to `choreo-tui` and, once a session is attached, `choreo-tui — <session title>` (emitted only on change, cleared on job-control suspend and at exit), and reports each session's state to the terminal via the **Program Status Protocol** (OSC 7501): idle/working from the live session status, plus a `done`/`error` outcome (and `idle` after a cancel) that survives the prompt which follows it — so a background agent that just finished keeps its `done` record after its status drops to idle. A `working` record also carries `progress` (0-100) where the client has an honest figure for how much of the work is done — a retrying request reports its attempt count, while the context-window fill gauge stays on the OSC 9;4 progress bar rather than in `progress`. A live `/login` (OAuth or device-code) flow publishes its own `blocked` record with `kind=auth`, titled with the account and carrying the streamed status line, and is cleared when the modal closes or the flow is cancelled. The record's `title`/`msg` fields are stripped of control characters and capped to the protocol's byte limits. Every report is a per-session (or per-login) *child* record, so a terminal that maps the OSC 9;4 progress bar onto the status *root* record never has a progress update wipe a real status report.
- Pointer shape over hoverable targets — the client sets the mouse pointer's shape (OSC 22, using CSS cursor names that Ghostty, kitty and foot accept) to say what is under it: a **pointing hand** over the scrollbar column and over the clickable reasoning / tool-result headers, an **I-beam** over the chat history's selectable text and over the composer input box, and the ordinary **arrow** everywhere else. It follows the pointer position reported with **any** mouse event — motion, drag, click or wheel notch — not motion alone, so it keeps tracking on a terminal that reports a held button's movement as a drag (or that has stopped reporting motion altogether, in which case the next click or wheel notch re-enables mouse tracking), emitted only when the shape actually changes, reset to the arrow on job-control suspend and at exit, and recomputed from the current layout — so a pointer sitting over a target that disappears (a scrollbar hidden now that the history fits) falls back to the arrow without needing another mouse move. Each frame is also written inside a **synchronized update** (DECSET 2026) so the terminal presents it atomically instead of painting a half-drawn screen; terminals without the mode ignore the markers.
- `/continue` — continue a stopped/idle session by sending a "Please continue." prompt
- `/stop` (or `Esc`) — stop the request running on the attached session, which also terminates the command it is running: its whole process group gets `SIGTERM` and a short grace before `SIGKILL`, while a process you detached on purpose (`setsid`, `nohup`) survives. Same as `/cancel 0`.
- `/undo` — undo the most recent user turn together with every still-live turn after it (the whole assistant response subtree); only honoured while the session is idle
- `/redo` — redo the most recent undo batch (one batch per `/undo`, restored newest-first; cleared if new input is sent; only honoured while the session is idle)
- any other input — sent as a prompt

In `choreo-tui`, `Ctrl+C` is a deliberate no-op (raw mode has no copy/sigint,
and the chord must not insert a literal `c`); use `Alt+Q` (or `/quit`) to exit
the local client and disconnect from the daemon without requesting daemon
shutdown.

## Security model

The daemon starts **locked**. It publishes its authoritative keystore status
on the wire (`DaemonMessageType::Keystore { state }`, with `Unbound`/`Locked`/
`Unlocked`) to each client at subscribe time and on every transition. When a
client connects and the daemon's keystore has NO binding yet (the `Unbound`
status), the client AUTO-BINDS it once per connection: it mints a
fresh 32-byte key with its CSPRNG, records it into `known_servers.toml`
(pre-send — an unbound daemon adopts whatever key arrives first, so the record
matches the binding even if the confirmation is lost), and sends
`ClientMessageType::BindKeystore`; the daemon adopts the key (loud `KEYSTORE
BOUND` log), replies `Bound`, and is unlocked. There is no `/bind-key`
command — binding is never user-triggered. Once bound, clients resolve their
per-daemon unlock key (the stored per-daemon key, else the legacy raw
`identity.pk` file, which is copied into the store on first use) and send it
via `ClientMessageType::Unlock`. Unlock is strictly VERIFY-ONLY — it verifies
against the binding (`KeystoreUnbound` means "no binding yet"; `LockedError`
means "bound but wrong key") and never creates one — and the daemon decrypts
all stored credential blobs into memory on a match. `AddCredential` carries
the credential as a TYPED plaintext value and no key at all: the daemon
ENCRYPTS it to its own binding public key before persisting it, and the add
REQUIRES an already-unlocked keystore (a locked daemon rejects it with
`CredentialAddFailed` and does not change lock state — there is no implicit
unlock). Keys are recorded into `known_servers.toml` only on the
daemon's targeted confirmation (`Unlocked` / `Bound`);
nothing is ever auto-deleted (`KnownServers::remove(addr)` re-pair is the
only removal path).

**Multi-client provisioning:** the first client to connect to a fresh daemon
binds it with a minted key; other clients get `LockedError` until the key is
shared out-of-band (add `unlock_key` to their `known_servers.toml` entry, or
use `/unlock <base64-key>`). Resetting the daemon's database invalidates its
binding; the next connect auto-binds a fresh key.

- Credentials are encrypted per-credential with ECDH (X25519) + HKDF +
  AES-256-GCM to the daemon's keystore pubkey; the daemon ENCRYPTS each
  incoming `AddCredential` plaintext to its own binding before persisting it.
- `/lock` destroys all in-memory credentials and returns the daemon to the
  locked state.
- **Keystore status is broadcast to every client.** The daemon tracks its
  authoritative keystore status (`Unbound` — no binding yet; `Locked` — bound
  but no cleartext in memory; `Unlocked`) and pushes `DaemonMessageType::Keystore
  { state }` to each freshly-connecting client at subscribe time and to all
  activity subscribers on every transition. `Unbound` is what lets a first-run
  client auto-bind; `Locked`/`Unlocked` drive the banner. The TUI latches this
  into a persistent `keystore_locked` flag that drives a status-bar banner
  (`🔒 keystore locked`) which survives every keypress, shows the locked state
  at startup, rejects prompts to a locked daemon with clear "daemon is locked —
  unlock it first" feedback instead of silent failure, and suppresses the
  `X / ?` context readout while credentials are not loaded. So one client
  unlocking (or locking) updates every other connected UI immediately.
- The unlock key is zeroized after use; lock/unlock does not interrupt session
  browsing — credentials are only needed at prompt time.
- Remote connections (over TCP) use the Noise IK handshake with X25519 key
  agreement, giving an authenticated, encrypted transport for clients like
  `choreo-gui` (via `--tcp-addr` / `--server-pubkey <base64>`). TCP wire v5
  prepends a 1-byte handshake-mode preamble: `0x01` selects Noise IK (the
  normal mode, client already knows the server's pinned public key) and
  `0x02` selects
  Noise XX first contact, where the client does not yet know the server's
  key — the handshake reveals it, the client verifies its base64 public key
  out-of-band before any protocol traffic (in particular the `Unlock` that
  carries the daemon's private key) is sent, and IK is used for every
  connection after that. The mode byte is cleartext, but the handshake binds it
  into the Noise prologue, so the flow a connection runs is the one its client
  chose: a rewritten byte fails both ends' handshakes instead of switching modes.
- The client-side trust flow (SSH `known_hosts` model): the daemon's key is
  learned on first contact via the XX probe and confirmed by comparing its
  base64 public key with the daemon operator, then pinned to
  `~/.config/choreographr/known_servers.toml`; every later connection
  authenticates against the pin and a changed server key fails LOUDLY with
  the pinned public key and re-pair guidance (`--trust-pubkey <base64>`
  pre-approves the key for headless clients). That file also carries
  the per-daemon private unlock keys, so it is written and read `0600`,
  opened with `O_NOFOLLOW` on both paths, and checked to be a regular file
  owned by the current user — a symlink or foreign-owned file is refused, and
  a refused read degrades to an empty store (re-confirmed first contact).
  Client keys are
  provisioned out of band into the daemon's `authorized_clients.toml`, which
  the daemon HOT-RELOADS: adding a client key takes effect on the next
  connect attempt without restarting the daemon (a missing or unparseable
  file during a reload keeps the current keys; only a valid rewrite —
  including an intentionally empty one — changes authorization). Two
  enrollment mechanisms share the same file and lock discipline:
  `choreographr acl-add <base64-pubkey>` (local CLI, works while the daemon
  is locked, needs no socket) and `/acl add <base64-pubkey>` from a TUI/GUI
  connected over the LOCAL Unix socket (remote clients are refused — the
  approver for a trust decision must be at the machine). The daemon also
  broadcasts an `AclUpdated` count to connected clients on every change.
  Either side's public key is obtained with `choreographr pubkey` on that
  machine, which prints it as one base64 line on stdout and — being a
  read-only export — never creates an identity: the daemon derives its public
  key from `transport.sec` and writes no public-key file.

## Monitoring

The daemon can expose an OpenMetrics (Prometheus) endpoint:

```bash
cargo run --release -p choreographr -- --metrics-addr 127.0.0.1:9464
```

When `--metrics-addr` is provided, a dedicated HTTP thread serves `GET /metrics`
at the given address. Without the flag, no metrics server is started. Metrics
include session counts, connection counts, request latency, API call latency,
tool execution time, error breakdowns, and process-level metrics (RSS, CPU,
file descriptors).

Metrics are compiled in via the `metrics` cargo feature, which is
**off by default**. A plain build omits the Prometheus machinery entirely. To
enable the endpoint:

```bash
cargo run --release -p choreographr --features metrics -- --metrics-addr 127.0.0.1:9464
```

Release binaries enable `metrics` explicitly via
`scripts/release.sh`, so installed binaries keep the `/metrics` endpoint. When
a build was made without the feature, the `--metrics-addr` flag is still
accepted but the daemon refuses to start with a clear error telling you to
rebuild with `--features metrics`.

## Blockchain tools

Read-only EVM and Substrate/Polkadot queries (`evm_chain`, `evm_balance`,
`evm_token_balance`, `evm_block`, `evm_transaction`, `evm_call`, `evm_gas`,
`evm_logs`, `evm_nonce`, `evm_resolve`, `subxt_chain`, `subxt_balance`,
`subxt_query`, `subxt_block`) live in the `choreo-blockchain` crate (alloy +
subxt + the tokio sidecar runtime they need). They are compiled in via the
`blockchain` cargo feature, which is **off by default** — a plain build omits
alloy/subxt/tokio entirely. To enable:

```bash
cargo run --release -p choreographr --features blockchain
```

Once enabled, the tools are registered under the `blockchain` tool group, which
the model activates per-session with `load_tools blockchain`. In a session, they
need no credentials — they query public RPC endpoints.

## Choreographr Coordination Platform tools

Publish/retract items, revisions, profiles, and account pins against the
Choreographr Coordination Platform (a Substrate content registry with content
stored on IPFS and revisions resolved through an event indexer) live in the
`choreo-content` crate (subxt + IPFS + the tokio sidecar runtime for signed
chain writes). They are compiled in via the `content` cargo feature, which is
**off by default** — a plain build contains no such tools at all. To enable:

```bash
cargo run --release -p choreographr --features content
```

Once enabled, the tools are registered under the `content` tool group, which
the model activates per-session with `load_tools content`. Persisted sessions
that predate the rename still carrying the old `coord` group name silently
ignore it.

## Testing & development

The workspace uses [cargo-nextest](https://nexte.st) as its primary test runner:
it executes every test in its own process, in parallel across all cores, and
gives per-test timeouts and retries. Install it once with
`cargo install cargo-nextest` (or `brew install nextest` on macOS); the aliases
below fail with "no such command" until it is on `PATH`. The unit-vs-integration
split is the same as libtest's — integration tests live in crate-level `tests/`
and are marked `#[ignore]`. Each crate keeps its integration suite in ONE
`tests/it/main.rs` binary (one module per former `tests/*.rs` file), NOT one
binary per file: cargo compiles each `tests/*.rs` into a separate binary that
statically links the whole library, so a 33-file suite meant 33 relinks on
every change. Nextest still runs every test in its own process, so the
consolidation changes nothing observable (see AGENTS.md):

```bash
cargo test-fast          # unit tests (nextest, parallel)
cargo test-lean          # unit tests with every optional feature off (nextest)
cargo test-integration   # integration tests — the #[ignore] suite (nextest)
cargo test-all           # everything in one pass (nextest)

cargo test                  # unit tests (libtest, serialized across binaries)
cargo test -- --ignored     # integration tests (libtest)
cargo clippy --workspace    # lints
cargo fmt --all             # formatting
```

`cargo test-lean` is the feature-off run: it compiles the workspace with every
optional feature that is NOT in `default` disabled (metrics, blockchain,
mimalloc), which is the only
way the metrics no-op stub backend and the feature-off `--metrics-addr` startup
refusal in `server/lifecycle.rs` get built — the `--all-features` aliases never
compile that configuration, so `test-lean` guards against the stubs drifting
out of sync with the real backend. The MCP tool group is on by default now, so
`test-lean` compiles the real backend; the feature-off `McpManager` stub is
exercised by the iOS build instead (it consumes `choreo-daemon` with
`default-features = false`).

The nextest profile lives in `.config/nextest.toml`: `fail-fast = false` (run
the whole suite even after a failure) and a 120s `slow-timeout` that aborts any
hung test. On a 16-core machine a warm `cargo test-all` clears the entire suite
(~4,100 tests, unit + integration) in ~10s wall. `test-all` excludes
`choreo-gui` (its Slint/Skia stack is too heavy for every gate run, matching its
`default-members` exclusion); run its tests with `just test-gui`. Nextest wins on
two fronts: it
parallelizes across test binaries (libtest runs them one at a time) and runs
every test in its own process — which is also why the one-binary-per-crate
layout above costs nothing in isolation. Useful raw nextest invocations:

```bash
cargo nextest run --workspace -E 'test(ignored)'   # filterset: integration only
cargo nextest run --workspace --retries 2          # retry flaky tests
cargo nextest run --workspace --partition count:1/2   # shard for CI
```

Note that the `test-*` aliases bake in `--workspace`, so passing `-p <crate>`
to them is rejected by cargo (conflicting flags) — run
`cargo nextest run -p <crate>` directly to scope a run to a single crate.

The MCP client is additionally checked against the official
`@modelcontextprotocol/conformance` **client** suite: `just mcp-conformance`
(or `scripts/mcp-conformance.sh`) builds the `mcp-conformance-client` harness and
runs the pinned suite against it for **both protocol eras** — the stateful
2025-11-25 wire and the stateless 2026-07-28 wire — diffed against the committed
expected-failures baseline at
`choreo-mcp/tests/conformance/expected-failures.yml` (it needs Node.js and
network access, so it is a CI/release-time gate, not part of `pre-commit`). Every
non-auth client scenario passes on both wires; the baseline records the OAuth
scenarios (the bare conformance client connects with a static, unauthenticated
transport and drives no sign-in, so it never gets past the server's 401
challenge) and the un-advertised elicitation scenario. A new regression fails the
run; so does a baseline entry
that has started passing, which is how the baseline shrinks as gaps are fixed.

### justfile

A [`justfile`](./justfile) wraps the common workflows above (and the daemon run
commands) in one place — `just` lists every recipe, and `just help` explains the
prerequisites. Install `just` with `cargo install just` (or `brew install just`
on macOS); the recipes require the same toolchain as the
[Build from source](#build-from-source) section (cargo ≥ 1.100 + zig), and
nextest only where noted:

```bash
just preflight            # verify cargo + zig (+ optional nextest) are present
just build                # cargo build --workspace (release by default)
just check                # cargo check --workspace --all-targets (fastest CI signal)
just check-macos          # macOS cross-compile gate: type-check every lib for aarch64-apple-darwin
just check-windows        # Windows cross-compile gate: type-check every lib for x86_64-pc-windows-gnu
just check-cross          # both foreign-target gates above in one command (check-windows + check-macos)

just test                 # full suite via nextest (alias of just test-all)
just test-fast            # unit tests via nextest
just test-lean            # unit tests, every optional feature off (nextest)
just test-integration     # integration tests (the #[ignore] suite) via nextest
just test-libtest         # unit tests via libtest (no nextest required)
just test-crate choreo-proto   # a single crate via nextest
just test-gui             # the GUI crate alone (excluded from `test-all`/`test-fast`)
just msrv                 # check the workspace on the declared MSRV floor (root Cargo.toml's `rust-version`)
just coverage             # line coverage of the test-all suite (cargo-llvm-cov ≥ 0.9.1; extra args pass through, e.g. --html --open)
just coverage-lcov        # the same as an lcov file + per-crate summary table (what the coverage CI job runs)

just fmt                  # cargo fmt --all
just clippy               # lint the workspace (all targets + features)
just check-supply-chain   # dependency gate: deny.toml bans + RustSec advisories + cache scan
just install-cargo-deny   # install the policy tool (cargo-deny) that check-supply-chain prefers
just pre-commit           # the commit gate: clippy-strict + test-all + fmt
just pre-release          # the release gate: preflight + release-state + fmt-check + clippy-strict + test-all + the supply-chain guard + crates.io token check, then push master + dispatch the release-workflow dry run
just release-notes X.Y.Z  # preview the release notes, generated from commit messages by git-cliff
just check-release-state  # release preflight: on master, clean, not behind origin/master
just check-crates-io-token  # confirm the stored crates.io token authenticates (release preflight)
just release-workflow-dry-run  # push master + kick the release workflow (workflow_dispatch; builds all platforms, creates no release)

just daemon -v            # run the daemon with debug logging
just tui / gui / im / acp # run the other clients (im takes e.g. `just im telegram`)
```

`just --set profile debug build` switches the build profile (default `release`);
`CARGO_FLAGS` (env) appends flags to every cargo invocation. The nextest-backed
recipes (`test`, `test-fast`, `test-lean`, `test-integration`, `test-all`,
`test-crate`, `shard`, `retry`) fail with an install hint until `cargo-nextest`
is on `PATH`. The coverage recipes additionally need cargo-llvm-cov ≥ 0.9.1 and
the `llvm-tools-preview` component (`just install-cargo-llvm-cov` installs
both); the `coverage` CI workflow runs `just coverage-lcov` and posts the
per-crate table on each run's summary page.

### Android (Termux) binaries

The suite binaries (`choreographr`, `choreo-tui`) run under Termux on
Android. `scripts/build-android.sh`
 cross-builds them via [cargo-ndk](https://github.com/bbqsrc/cargo-ndk) and
stages them in `target/android/<abi>/` — the staging tree that BOTH Termux
release channels consume: `scripts/build-deb-termux.sh` packages it into the
Termux-native `.deb` (`Architecture: aarch64`, files at Termux's real
`$PREFIX` path `./data/data/com.termux/files/usr/bin/` — its dpkg installs
against `/` with no chroot, so the package carries the absolute on-device
path like upstream Termux packages do; no `Depends:`, no maintainer scripts —
the release-page artifact), and the raw
`adb push` flow below remains the tarball fallback. (The staging lives under
cargo's `target/`, not `dist/`: `dist/` holds only final publishable
artifacts.) It temporarily strips the
workspace's per-profile `rustflags`
(same mechanism as `just build-stable`) — profile rustflags apply regardless of
`--target`, and `-C target-cpu=native` would emit host-CPU code that traps on
Android devices. The scripts auto-detect common package-manager layouts
(`/opt/android-ndk`, `/opt/android-sdk`) with no environment variables needed.

#### One-time build-environment setup

Principle: **nothing under `/opt` is ever modified** — package-manager trees
(Arch: `/opt/android-ndk`, `/opt/android-sdk`) stay root-owned and read-only.
The SDK that gradle and the `android` CLI write into lives in your home
directory (`~/Android/Sdk`, Google's own default location), and the NDK is
*read* from `/opt` via a symlink *inside your home SDK*. Arch package names
shown; other distros: the Google NDK/cmdline-tools zips or distro packages.

```bash
# 1. Rust cross-compilation targets (needed for both workflows):
rustup target add aarch64-linux-android x86_64-linux-android

# 2. cargo-ndk — drives the NDK toolchain for the suite binaries:
cargo install cargo-ndk

# 3. Packages (Arch/AUR): gradle drives the GUI's Android build (see the
#    note below); the rest are the NDK, the SDK cmdline-tools, and adb:
paru -S android-ndk android-sdk-cmdline-tools-latest android-tools gradle

# 4. A JDK for the gradle APK build (see note below) — JDK 17/21/25 all work;
#    JDK 26+ does NOT (gradle's Groovy rejects class file major version 70):
paru -S jdk21-openjdk

# 5. User-owned SDK in the standard location (all unprivileged — the AUR
#    cmdline-tools stay in /opt; we just borrow their binary via a symlink):
mkdir -p ~/Android/Sdk/cmdline-tools
ln -sfn /opt/android-sdk/cmdline-tools/latest ~/Android/Sdk/cmdline-tools/latest
ln -sfn /opt/android-ndk ~/Android/Sdk/ndk/$(sed -n 's/^Pkg.Revision *= *//p' /opt/android-ndk/source.properties)
export ANDROID_HOME="$HOME/Android/Sdk"   # persist in your shell config

# 6. SDK components (unprivileged; the `android` CLI replaces sdkmanager and
#    handles licenses automatically):
android sdk install platforms/android-35 build-tools/36.0.0
```

> **JDK version note.** `just gui-android` runs gradle
> (`android/build.gradle.kts`, AGP 9.5.3, which needs Gradle 9.6.0 or newer),
> which fails under JDK 26+ with `BUG! exception in phase 'semantic analysis' …
> Unsupported class file major version 70`. The recipe therefore auto-selects a
> compatible JDK when `JAVA_HOME` is unset — preferring JDK 21 (LTS), then 25,
> then 17 under `/usr/lib/jvm` — and falls back to the default `java` with a
> warning. Set `JAVA_HOME` yourself if your JDK lives elsewhere (Nix, sdkman, …).

If you set `ANDROID_HOME` in your shell config, the build scripts pick
everything up automatically; there is no privileged step anywhere in the
day-to-day workflow.

#### Building

```bash
just android-check                        # dry run: verify prerequisites, print what would run
just android-binaries                     # build aarch64 (arm64-v8a)
just android-binaries -- --emulator       # also build x86_64 for the emulator
just package-deb-termux                   # package target/android/arm64-v8a into the Termux .deb (no rebuild)
just gui-android                          # cargo-ndk builds the choreo-gui cdylib into android/app/src/main/jniLibs, then Gradle packages a debug APK
just gui-android bundleRelease            # the same, ending in the release AAB Google Play needs (the argument is the Gradle task)
```

Deploying the suite binaries to a Termux device:

```bash
# Option 1 — the .deb (built by `just package-deb-termux`; what the release
# page ships). Push it, then install inside the Termux shell:
adb push dist/choreographr-termux_*.deb /sdcard/choreo/
# inside the Termux shell (adb cannot write Termux's private app dir):
pkg install /sdcard/choreo/choreographr-termux_*.deb   # binaries land in $PREFIX/bin

# Option 2 — the raw tarball fallback:
adb push target/android/arm64-v8a/* /sdcard/choreo/
# then inside the Termux shell (adb cannot write Termux's private app dir):
cp /sdcard/choreo/* $PREFIX/bin/ && chmod +x \
  $PREFIX/bin/choreographr $PREFIX/bin/choreo-tui
```

### Supply-chain security

The workspace depends on `arrayref` (pinned at `0.3.9`) transitively — through
`tiny-skia` → `usvg`/`resvg` for SVG rendering in the daemon and TUI, and
`blake2b_simd` → `subxt` (blockchain feature). On 2026-08-20 the `arrayref`
maintainer's crates.io account was compromised and `arrayref@0.3.10` was
republished with a dependency on payload-downloading build scripts (RUSTSEC-2026-0260,
[Rust blog](https://blog.rust-lang.org/2026/08/20/supply-chain-attack-on-arrayref/));
it was live for ~86 minutes before deletion. The defenses below make that class
of attack fail loudly instead of landing silently:

- **Committed `Cargo.lock`** with package checksums is the first line: builds
  resolve exactly what the lockfile pins. `just test-all`, `just clippy`, and
  `scripts/release.sh` all pass `--locked`, so the committed lockfile is
  authoritative and a silent regeneration fails instead of re-resolving against
  the live registry.
- **`deny.toml`** (enforced by `cargo-deny` via `just check-supply-chain`)
  hard-bans every version from the 2026-08-20 attack (`arrayref@0.3.10`,
  `internment@0.8.7`, `append-only-vec@0.1.9`, and the six deleted payload
  crates `proc-macro1`/`proc-macro-en`/`aovine`/`arone`/`aronenao`/`tinymember`
  by name), fails on any RustSec vulnerability or "malicious" advisory, and
  restricts all sources to crates.io.
- **`scripts/check-supply-chain.sh`** runs three layers: a scan of the local
  `~/.cargo/registry` cache for the deleted malicious `.crate` files (the Rust
  blog's own remediation `find` — neither cargo-deny nor cargo-audit can see
  idle cache files), then `cargo-deny` (preferred) or, as a fallback,
  `cargo-audit` plus a literal lockfile scan. It is a release guard: the release
  workflow runs it before publishing, and `just check-supply-chain` runs it locally.

RustSec advisories for the attack (`RUSTSEC-2026-0260` and friends) are in the
advisory database cargo-deny/cargo-audit fetch automatically, so any future
introduction of a flagged crate also fails the gate. For the strongest — and
heaviest — hardening, `cargo vendor` + a `[source]` replacement in
`.cargo/config.toml` would make builds bit-for-bit reproducible from a checked-in
dependency snapshot; it is intentionally not enabled (repo size).

## Packaging & releases

Release tooling lives in [`scripts/`](./scripts) and the packaging assets it
consumes in [`packaging/`](./packaging) — see `packaging/README.md` for the
per-asset breakdown. The end-to-end runbook for cutting a release (crates.io
publish, the build hosts, GitHub release, Homebrew/AUR/choreographr.com
updates) is [`RELEASE.md`](./RELEASE.md). The one-command flow is:

```bash
just release                # dry-run: build, tarball, SHA256SUMS, .deb/.rpm (never uploads)
just release-upload         # also run `gh release create`
just release-allow-dirty    # dry-run from a dirty tree (staged-but-uncommitted changes)
just release-tap            # dry-run: bump the Homebrew tap formula from dist/ (never pushes)
just release-tap -- --push  # commit + push the tap bump to choreographr/homebrew-choreographr
just smoke-test             # validate the tarball `just release` just built
just package-deb / package-rpm   # rebuild only the .deb / .rpm from existing artifacts
just install                # run the pinned-version installer locally (not via curl|sh)
```

Equivalently, invoke the scripts directly:

```bash
scripts/release.sh                 # dry-run: build, tarball, SHA256SUMS, .deb/.rpm
scripts/release.sh --upload        # also run `gh release create` (never uploads by default)
scripts/update-homebrew-tap.sh     # dry-run: bump the tap formula (never pushes)
scripts/update-homebrew-tap.sh --push   # commit + push to choreographr/homebrew-choreographr
scripts/smoke-test.sh dist/choreographr-<version>-x86_64-unknown-linux-gnu.tar.gz
```

Prebuilt installs (no Rust toolchain needed) use `scripts/install.sh`, which
pins the version and verifies a SHA-256 checksum before extracting the
shipped binaries (`choreographr choreo-tui` — `choreo-mcp` is a library-only
crate and ships no binary; the `choreo-im`/`choreo-acp` bridges are
feature-gated and source-build only). On Linux it also checks the host's GNU
libc is >= 2.28 and errors on hosts without GNU libc (musl-based systems). The
systemd unit / launchd agent is
installed but **never auto-enabled** — the daemon is a user service and
starting it is an explicit choice (`systemctl --user enable --now
choreographr`).

## Troubleshooting

- `choreo-tui` writes its diagnostics to
  `$XDG_STATE_HOME/choreographr/tui-<pid>.log` (falling back to the platform
  temp dir); check there for client-side issues, and pass `-v`/`-vv` for more
  detail.
- The daemon writes `$XDG_STATE_HOME/choreographr/daemon-<pid>.log` under no
  base dir (or `{base}/log/daemon-<pid>.log` under `--base-dir`) and also mirrors
  to stderr (journald captures that for the service unit); the first line of
  every run prints the exact path. Use `-v`/`-vv` for more detail, or set
  `RUST_LOG`. Every binary takes the same `-v`/`-q` flags (explicit flags win
  over `RUST_LOG`).

## License

[Apache License 2.0](LICENSE)

The GUI is built with [Slint](https://slint.dev), used under the Slint
Royalty-free Desktop, Mobile, and Web Applications License.

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)
