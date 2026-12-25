# Plan: a WebSocket transport (wss) for a browser / iOS-PWA client

**Status:** proposed — research complete; **nothing implemented** (no source changes in this
change). The recommendation is to add a **browser-facing WebSocket listener** to `choreo-daemon`
speaking the existing MessagePack envelope, with **TLS terminated in front of the daemon** and a
**paired browser token** as the browser's credential. The framing is an own RFC 6455 server subset
in `choreo-transport`, not `tungstenite` and not a tokio runtime.
**Lifecycle:** this is a **design record**. If the work is adopted, delete this file once it lands
— nothing written during implementation may reference it (rustdoc, `ARCHITECTURE.md`, `README.md`,
release notes and commit messages must stand on their own). If the identity decision in §4.4
settles as *no* (no browser credential the product will accept), keep the file and mark it
`rejected`: the reasoning about why a Noise key cannot live in a browser is not recoverable from
the shipped code.
**Date:** 2026-12-23
**Targets:** `choreo-transport` (new `ws` module: handshake + frame codec), `choreo-daemon`
(`server/lifecycle.rs`, `server/connection/{threads,writer}`, `server/acl.rs` or a sibling token
store, `cli/`), `choreo-proto` (frame.rs's version-9 block, if an `Authenticate` request is added),
`ARCHITECTURE.md`, `README.md`. `choreo-client-core` is untouched (a browser client is not a Rust
client).
**Touches:** `choreo-daemon/src/server/lifecycle.rs` (accept thread + shutdown wake),
`choreo-daemon/src/server/connection/threads/` (new `ws.rs`), `choreo-daemon/src/server/connection/writer.rs`
(new `WsConnectionWriter`), `choreo-daemon/src/server/connection/conn.rs` (`is_unix: bool` → trust
domain), `choreo-daemon/src/server/connection/handlers.rs` (capability gate), `choreo-daemon/src/cli/mod.rs`
(`--ws-addr`, `pair` subcommand), `choreo-daemon/src/server/acl.rs` (token store sibling).

**Line references are as of the commit this was written against.** They are pointers, not contracts.

> **TL;DR.** A browser can reach none of the daemon's transports today: no Unix socket, no raw TCP,
> no Noise handshake. Reaching a PWA needs **two** new things, and only one of them is a protocol
> change: a **WebSocket listener** (the browser's only bidirectional, server-push, plain-HTTP
> reachable channel) and a **credential a browser can hold**. The second is the hard one — the
> whole TCP trust model rests on a static X25519 key that lives in a file on the client machine,
> which a browser cannot have. The recommendation is a bearer **pairing token** (32 random bytes,
> stored hashed, hot-reloaded, revocable) as a third trust domain beside the local Unix socket and
> the Noise key, and **TLS terminated by a reverse proxy in front of the daemon** — which also
> serves the static PWA, gives a real HTTPS origin for iOS install, and keeps the daemon's
> thread-only, single-reader/single-writer-per-connection shape intact because a plaintext TCP
> stream can be cloned into the two threads. That split is also why blocking `tungstenite` does not
> fit (§4.3): its `WebSocket` cannot be split across threads. The one product-level prerequisite
> that is not transport work is **reconnect-and-resume** (QUIC plan, Phase 2): iOS suspends a
> home-screen web app's socket the moment it is backgrounded, so a PWA without the resume path is
> a chat window that loses its live stream every time the phone locks.

---

## Table of contents

1. [What the transport is today](#1-what-the-transport-is-today)
2. [What a browser needs that the daemon does not have](#2-what-a-browser-needs-that-the-daemon-does-not-have)
3. [What the WebSocket transport would change](#3-what-the-websocket-transport-would-change)
4. [Design decisions](#4-design-decisions)
5. [Phases](#5-phases)
6. [Decisions needed](#6-decisions-needed)
7. [Deliberately out of scope](#7-deliberately-out-of-scope)
8. [Testing strategy](#8-testing-strategy)
9. [Documentation](#9-documentation)
10. [Definition of done](#10-definition-of-done)

---

## 1. What the transport is today

| Concern | Today | Where |
|---|---|---|
| Transports | Unix domain socket (default); TCP + Noise IK/XX (`--tcp-addr`); in-process crossbeam pair for the embedded daemon | `server/lifecycle.rs`, `server/connection/threads/{unix,tcp,embedded}.rs`, `choreo-daemon/src/embedded.rs` |
| Framing | 4-byte BE length prefix + named MessagePack `(PROTOCOL_VERSION, message)`; `MAX_FRAME_SIZE` = 64 MiB | `choreo-proto/src/frame.rs`, `choreo-proto/src/io/len_prefix.rs` |
| Envelope | `ClientMessage { id, inner }` / `DaemonMessage { id: Option<u64>, inner }`; one terminal reply per request | `choreo-proto/src/types/{client,daemon}.rs` |
| Version gate | No negotiation: a frame whose version byte ≠ 9 is rejected before the body is decoded | `choreo-proto/src/frame.rs` (`decode_frame`) |
| Concurrency | One reader thread + one writer thread per connection, fed by one unbounded crossbeam channel; single-writer-per-socket invariant | `server/connection/{conn.rs,writer.rs}` |
| Outbound policy | Lag eviction at 64 MiB/client, 512 MiB daemon-wide; `ShuttingDown`/`Evicted` flushed then socket closed by the writer thread (notify-before-EOF) | `choreo-daemon/src/broadcast.rs` |
| Timeouts | Per-syscall stall 5 s + per-message budget; a stalled transfer poisons the connection | `choreo-proto/src/io/policy.rs` |
| Identity | Noise IK against a pinned X25519 key; client key provisioned out of band into `authorized_clients.toml`, hot-reloaded through an `ArcSwap` | `server/acl.rs`, `choreo-transport/{key,handshake}`, `choreo-client-core/src/connection/` |
| Keystore | Daemon starts locked; a 32-byte CSPRNG unlock key is bound by the first client (TOFU `BindKeystore`) and verified by `Unlock`; both are accepted on any transport | `server/connection/handlers.rs`, `choreo-daemon/src/daemon/keystore.rs` |
| HTTP in the daemon | One feature-gated `/metrics` server (`tiny_http`, `metrics` feature off by default) — no other HTTP surface | `choreo-daemon/src/metrics.rs` |
| WebSocket in the tree | `tungstenite` 0.30 (client `handshake` feature only) used by `choreo-content`'s indexer — no server-side WS anywhere | `Cargo.toml`, `choreo-content/src/indexer.rs` |

Two facts about the accept path matter for everything below. Both accept loops are `thread::spawn`
shells: `try_take_connection_slot` enforces the shared `MAX_CONCURRENT_CONNECTIONS` = 256 cap,
`register_client_writer` registers the client's writer sink **before** the connection thread is
spawned (so a connection accepted during shutdown still receives `ShuttingDown`), and the handle is
ferried back to the main thread's `tcp_client_tx` channel so the shutdown drain can join it. A
third listener must follow each of these or re-open a race the existing two already closed.

## 2. What a browser needs that the daemon does not have

### 2.1 Reachability: a transport the browser can open

A browser can open `http(s)`, `ws(s)`, WebRTC and (HTTPS-only) WebTransport. It cannot open a
Unix socket, a raw TCP socket, or run a Noise handshake against one. MessagePack and the
version gate are not a problem — WebSocket delivers whole binary messages, so one WS message *is*
one `encode_payload` / `decode_frame` payload and the 4-byte prefix is simply not written. The
only missing piece is the listener.

### 2.2 Trust: the credential a browser cannot hold

This is the part that is a design decision rather than plumbing. The TCP trust model is: a client
key pair exists on the client machine, its public half is provisioned into
`authorized_clients.toml` by an operator, and the Noise handshake proves possession. A browser
has no such store. Anything the page can present to prove identity is something an XSS on that
origin can also read (WebCrypto keys are usable by any script on the page; IndexedDB is readable;
a key in a service worker bundle is in the bundle). There is no browser-side equivalent of
`transport.sec` and the plan should not pretend there is.

So a browser is a **new trust domain**: it authenticates with something it can hold (a bearer
token) over a channel whose server half is authenticated by TLS, and it cannot be given the
privileges the local socket's "same uid" check or the Noise key's operator provisioning carry.

### 2.3 What an iOS PWA specifically requires

- **A secure context on a real HTTPS origin.** The home-screen install, the service worker and
  the install prompt all require HTTPS with a certificate the device trusts. A self-signed
  certificate is not a workable install path.
- **The socket dies on background.** iOS suspends the app (and its network stack) when it is
  backgrounded or the phone locks. A live WS session is not a persistent thing on the device; the
  app must **reconnect and resynchronise** on every foreground.
- **No background push through the socket.** Anything the user must see while the app is closed
  needs the Web Push path (home-screen web apps can subscribe since iOS 16.4; still only from a
  user gesture, and only for an installed app). That is its own project and out of scope here.

## 3. What the WebSocket transport would change

### 3.1 Wire

- Each WebSocket **binary message** carries exactly one protocol payload:
  `encode_payload(&(PROTOCOL_VERSION, message))` — no length prefix, because the message boundary
  already frames. Decoding is the existing `decode_frame::<ClientMessage>` (version gate included).
- Control frames (ping/pong/close) are transport-level and never reach the dispatcher.
- One new request is needed for the credential: `ClientMessageType::Authenticate { token }`,
  answered by the existing generic `Accepted`/`Failed` replies. The v9 shape is unreleased and
  may be amended in place; the version block in `choreo-proto/src/frame.rs` gains a paragraph and
  `PROTOCOL_VERSION` stays 9.
- No change to any other message; the browser speaks the same `ClientMessage` set as the TUI.

### 3.2 Trust domains

`ClientCtx::is_unix: bool` is currently the only trust input (checked once, for `AclAdd`). A
browser is a *third* domain and several handlers will want to ask about it, so the bool becomes
an enum owned by `server/connection/conn.rs`:

```
TrustDomain::{ Local,      // Unix socket + in-process embedded link
               Noise,      // paired X25519 transport key
               Browser }   // paired bearer token over TLS-terminated WS
```

`AclAdd` stays local-only. The browser's capability set is decided and written down in §4.4/§6
D5 — the default reading of the existing trust rule ("the approver for a trust decision must be at
the machine") refuses `Unlock`, `BindKeystore`, `AclAdd` (and `RemoveAccount`/`RemoveCredential`
if a least-privilege split is wanted) from the browser domain.

### 3.3 What is *not* changed

The connection state machine, lag accounting, eviction, and shutdown broadcast are
transport-agnostic by construction: `ClientConn::new` takes any `ConnectionWriter`, and
`writer_thread` is generic over it. A `WsConnectionWriter` is a new sink with a new `send_message`
body and the *same* `shutdown`. The accept path is a third copy of the established accept-thread
shape. Nothing about `SessionCommand`, the `DaemonState` maps, or session streaming changes.

## 4. Design decisions

### 4.1 Where TLS terminates

**Recommendation: in front of the daemon (a reverse proxy or a tunnel) for the first version.**
The daemon binds a plain `ws://` listener on loopback (or a private interface), and the proxy
terminates `wss://`. Reasons:

- **The install needs static hosting anyway.** A PWA is a bundle of JS/CSS/HTML plus a service
  worker; something must serve it over the same origin (or a CORS'd one) as the `wss` endpoint.
  The reverse proxy that serves the bundle is the proxy that terminates TLS — Caddy does both in a
  few lines with automatic Let's Encrypt issuance.
- **No TLS stack moves into the control plane.** The daemon's control plane has no TLS today;
  `rustls` is in the tree only through `ureq`/`reqwest` (aws-lc-rs provider). Making it a hard
  dependency of every daemon build across every shipped target (RISC-V, MIPS32, Termux, iOS) is
  the same cost the QUIC plan §3.3 declines.
- **It does not force the threading redesign** — see §4.3: a `rustls::StreamOwned` cannot be
  split across the reader and writer threads the way a `TcpStream::try_clone()` can.

**Consequence to state plainly:** a TLS-terminating proxy *sees the plaintext* of every session,
every streamed token, every `AddCredential` payload. Noise exists in part so no middlebox does.
If the deployment cannot accept that, the alternative is in-daemon TLS (`rustls`, certificate from
a file — ACME in-process is a separate project), which is Phase 3 and is coupled to §4.3.

### 4.2 Framing and the writer sink

- **Read path.** `read_ws_binary(&mut reader)` reads one WS message (reassembling continuation
  frames, capping the assembled size at `MAX_FRAME_SIZE` before allocating) and returns the
  payload bytes; the connection loop calls `decode_frame::<ClientMessage>`. Error classification
  mirrors the Unix thread: a clean close / EOF ends the loop, a protocol violation logs and closes.
- **Write path.** `WsConnectionWriter` holds a cloned `TcpStream`, encodes with `encode_payload`
  and writes one unmasked binary frame through `write_all_by` / `write_all_with_stall` with the
  same `message_budget(len)` + `effective_stall` policy the other sinks use; `shutdown` calls
  `TcpStream::shutdown(Both)` (which is what unblocks the reader's blocking read — the existing
  eviction/shutdown mechanism depends on it).
- **Large payloads.** A 64 MiB payload is a legal WS message and a browser will accept it; the
  daemon SHOULD fragment outgoing payloads into frames of ~1 MiB (FIN=0 + continuation), which is
  invisible to the page but keeps any single frame under a proxy's configured frame limit. Inbound,
  a browser may send one huge frame; the reader must accept a 64-bit length up to
  `MAX_FRAME_SIZE` and reject above it *before* allocating.
- **Ping.** The protocol already has `ClientMessageType::Ping` → `Pong`, and a browser's
  `WebSocket` cannot send a WS ping from JS. The **client** sends a protocol ping on an idle
  interval (a page has `setInterval`; the daemon gets no timer thread), which both exercises the
  stall policy and keeps an idle connection alive through a proxy's idle timeout. Server-initiated
  WS pings are optional (browsers auto-pong, and JS never sees them) and are not needed for v1.

### 4.3 Threading: why not `tungstenite`, and why not tokio

The daemon is thread-only: one blocking reader and one blocking writer per connection, the writer
owning the socket shutdown. A blocking `tungstenite::WebSocket<TcpStream>` cannot be split —
`read`/`write` both take `&mut self`, and the type exposes only `into_inner()` (which would drop
any bytes already buffered past the handshake). Three ways to get a WebSocket onto the existing
shape:

| Option | Fits the thread model? | Cost |
|---|---|---|
| **(a)** Own RFC 6455 server subset over two `TcpStream::try_clone()` halves: handshake + pure frame codec, reader thread parses frames, writer thread writes them, same `shutdown` trick | **Yes, exactly** | ~250 lines of codec + handshake, unit-tested; requires plaintext socket (so TLS must be in front) |
| **(b)** `tokio-tungstenite` on a dedicated tokio runtime thread; bridge per connection from the crossbeam writer channel | No — a second async runtime in the always-on control plane; today tokio lives only in the optional sidecar crates | New runtime, per-connection bridge thread/channel pair, `block_on` boundaries, and the daemon's `lib.rs` promise that its only runtimes are the sidecars stops being true |
| **(c)** Keep the socket in one connection thread and multiplex read + writer channel with a readiness poll (`poll(2)`/`mio`) | Yes, but | A hand-written reactor (fd + wakeup pipe) per connection, or a new dependency; and `mio`/readiness code is exactly what the blocking design avoids |

**Recommendation: (a)**. The frame dialect a browser actually uses is small and fixed (binary
frames, client→server masking, no extensions, no compression, no text payloads); it is a pure
codec over a buffer — model it as the pure core with the reader/writer threads as the I/O shell,
per the state-machine guidance — and test it against a real client (§8). The pieces that are
easy to get wrong (mask key XOR, 126/127 extended lengths, fragmentation reassembly, close
handshake, oversized length before allocation) are exactly the pieces a byte-level test table can
pin.

The handshake itself is: parse the request line and headers with a bounded read (cap the header
block), require `Upgrade: websocket`, `Sec-WebSocket-Version: 13` (answer 426 otherwise), a
`Sec-WebSocket-Key`, and an `Origin` in the configured allowlist (answer 403 otherwise);
respond 101 with `Sec-WebSocket-Accept = base64(SHA-1(key || GUID))`. This is where the
constant-string of RFC 6455 lands — it must live in `choreo-transport::ws` (the transport crate)
rather than the daemon, so the wire is the crate's contract as the Noise wire is, and the daemon
imports it the way it imports `handshake_responder_auto`.

### 4.4 Identity: a paired browser token

**A bearer token, minted by the operator, stored hashed, hot-reloaded, revocable.**

- **Minting.** `choreographr pair --label "iPhone PWA"` prints a single base64url token once and
  writes `{ id, label, token_hash = sha256(token), created_at }` into the config directory beside
  `authorized_clients.toml` (same advisory-locked append discipline as `acl-add`; works while the
  daemon is locked; no socket). The plaintext token is never written and is shown only at minting.
  `choreographr pair --revoke <id>` removes an entry; `--list` shows labels without hashes.
- **Checking.** A `SharedBrowserTokens` (the same `ArcSwap` hot-reload holder as `SharedAcl`, same
  policy: a torn parse keeps the current set, a valid empty file denies all) checked with a
  constant-time digest compare (`subtle` is already a workspace dep; digest comparison is the
  right shape because only hashes are stored).
- **On the wire.** Browsers cannot set an `Authorization` header on a WebSocket, so the token
  cannot ride a header. It must not ride the URL query string (that is what proxy access logs
  record). The clean carrier is the **first message** after the upgrade:
  `ClientMessageType::Authenticate { token }`, with the connection starting in an
  `AwaitingAuth` state that refuses — and after ≥ N failures closes — every other request. This is
  a small explicit state on the connection thread (state, event → decision; the I/O shell stays
  the reader loop), and it is the only place the WS path needs behaviour the other transports do
  not have. An unauthenticated connection also gets an **auth deadline** (the Noise handshake's
  budget shape) so a silent or slowloris peer cannot hold one of the 256 slots.
- **`Sec-WebSocket-Protocol`** is best left for a *protocol version hint* (e.g. `choreo.v9`):
  the browser sends it, the server can answer 400 on mismatch — a clean, early signal for a
  stale service-worker bundle whose cached JS still speaks an old version, instead of the in-band
  gate rejecting the first message. Optional, but cheap and it closes the PWA staleness failure
  mode the version gate is otherwise blind to.
- **Not usable from a browser:** the Noise path's `known_servers.toml` pin and `transport.sec`.
  The browser's server authentication is the TLS certificate (a public CA cert is stronger than a
  first-contact pin, and needs no pinning code).

### 4.5 Keystore and the browser

The daemon's keystore model is a 32-byte CSPRNG key bound by the first client (TOFU) and verified
by `Unlock`; no transport currently restricts either. The browser domain should not gain the
ability to bind or unlock: a page that can `BindKeystore` on a fresh daemon, or brute-force
`Unlock` (the daemon has no attempt throttling — there is none today because a remote attacker
holds neither the locked loopback nor a paired key), is a worse trust story than a TUI. **Browser
capability set for v1: sessions, run/stream, cancel, list models/accounts, read credentials'
existence (not values), MCP status/trust reads; refuse `Unlock`, `BindKeystore`, `AclAdd`.**
`AddCredential` is the one to decide (D5): it is a write that needs an already-unlocked keystore
and the protocol no longer carries a key, so a browser can legitimately add a provider key while
a trusted client has unlocked the daemon. That may be desirable (paste a key on the phone) or
not (a stolen token writes credentials) — a product call, not a technical constraint.

### 4.6 Liveness, limits, reconnect

- The stall + budget policy applies unchanged (the sink uses the same helpers); lag eviction
  works unchanged (the channel and counters are the daemon's, not the transport's); the 256-slot
  cap applies unchanged (the accept path shares `conn_count`).
- **Reconnect is the PWA's job, and it depends on the QUIC plan's Phase 2.** A fresh connection
  has a fresh `client_id`, no attached session, no subscription. Resume is:
  connect → authenticate → `AttachSession` → `GetSessionState` snapshot (potentially up to
  `MAX_FRAME_SIZE` for a long session) → re-subscribe. Doing that well (a delta, not a full
  re-send) is exactly the reconnect-and-resume work already scoped in
  `docs/plans/quic-transport.md`; **this plan assumes it, and a PWA without it will feel broken
  on iOS.** Whether the browser gets a cheaper resume is a separate question and should not be
  smuggled in here.

### 4.7 The browser's language: JavaScript is a default, not a proof

The Phase 2 bullets assume a TypeScript UI. That is a default position, and the browser-language
question was put to the code rather than assumed:

- `choreo-markdown` (pulldown-cmark + the `ammonia` HTML sanitizer + the math pretty-printer)
  **already compiles for `wasm32-unknown-unknown` unchanged** (`cargo check -p choreo-markdown
  --target wasm32-unknown-unknown` is clean), so a browser client can reuse the TUI's renderer and
  its sanitization policy instead of re-deciding XSS handling in JS.
- `choreo-proto` does **not** compile for wasm32 today: three errors, all the Unix-socket half of
  `io/path.rs` (`UnixStream` does not exist on wasm). A `cfg(target_arch = "wasm32")` split on the
  `io` module closes it; `choreo-shared`, its only local dependency, already builds for wasm.
- The wire is named MessagePack, which decodes straight into JS objects, and `ts-rs` generation
  from `choreo-proto` plus a stale-file test closes the type-drift gap — with one thing to check
  (the externally tagged enums, `{ "Variant": Content }`, against the generator).

What wasm does not change: the PWA surface is JavaScript regardless — WebSocket, service worker,
IndexedDB, the install prompt, notifications, Web Push. A wasm UI calls every one of those through
wasm-bindgen/web-sys glue, and adds a second build toolchain (wasm-bindgen version pinning, a
`trunk`/`cargo-leptos` step) to a CI whose gate is a single `just pre-commit` over the Cargo
workspace. Debugging an iOS PWA means Safari Web Inspector over a cable, whose wasm source-map
support has historically trailed Chrome DevTools — an expectation to verify on the Phase 0
device, not a fact to bank on.

So the default is **TypeScript for the UI and the protocol module, plus a narrow optional wasm
module for `choreo-markdown`** if the TUI's rendering policy is worth reusing — a single
`render(text) -> html` boundary, with no cross-language object mapping. A full Rust UI
(Leptos/Dioxus) wins only if the PWA becomes the primary interface and nobody is maintaining
TypeScript; it is a team-capacity call (D8), not a technical verdict.

### 4.8 Can the daemon itself be compiled to wasm and run in the browser? No

Recorded because it is the natural next thought ("if the daemon ran in the page, the app would
be frontend-only with nothing to install"). It fails at two independent levels.

**It does not compile for `wasm32-unknown-unknown`.** `cargo check -p choreo-daemon --target
wasm32-unknown-unknown --keep-going` fails in its dependencies before the daemon itself is even
reached: `errno` (via `rustix`: "the target OS is unknown"), `aws-lc-sys`'s build script (the
rustls provider behind `ureq`), `getrandom` (`wasm_js` config required), `mio` ("unsupported by
mio" — the default `mcp` feature pulls tokio/process-wrap) and `gix-sec`/`io-close`. With
`--no-default-features` the same failures remain plus `choreo-proto`'s `UnixStream`.

**Even if it did, the runtime substrate is absent.** On wasm32-unknown-unknown the Rust standard
library is stubs that fail at runtime: `sys/thread/unsupported.rs` returns
`Err(UNSUPPORTED_PLATFORM)` from `Thread::new` (so `std::thread::spawn` panics), and `fs`, `net`,
`process`, `time`, `random`, `paths`, `env`, `args` are all `unsupported` modules. The daemon is
built out of exactly those: a command-loop thread, one thread per connection and per session,
blocking `TcpStream`/Unix sockets, `redb` on the filesystem, `std::process::Command` for the
shell tool, MCP stdio, git (`gix`) and `headless_chrome`, `signal-hook`, blocking `ureq`, and
`Instant` deadlines throughout.

That is not a portability task, it is a different program: the daemon's value IS the machine —
spawning tools, mutating real files, driving real Chrome, holding the keystore, listening. A page
has no processes (so no shell, no MCP stdio, no git, no headless browser), no filesystem beyond
OPFS, no listening socket, no background life on iOS, and a fresh instance per tab. A browser-side
"mock daemon" is possible only by deleting everything the daemon exists to do.

Worth keeping separate: `choreo-keystore`'s crypto (scrypt/AES-GCM) could be shimmed over
WebCrypto and `choreo-proto`/`choreo-markdown` do compile with small changes — modules, not the
daemon. Hosting the daemon under WASI is not a shortcut either: WASI preview 1 has no sockets,
subprocesses are unavailable in Workers, and threads need the `wasm32-wasip1-threads` shared-memory
target.

## 5. Phases

Ordered so that the riskiest product assumptions are tested before any daemon code exists.

### Phase 0 — prove the iOS PWA path (no Rust changes)

- A static bundle served over HTTPS from a real origin (a reverse proxy with an automatic cert)
  with a manifest and a service worker; install from Safari on an iOS device; confirm add-to-home,
  the standalone window, and the kill-on-background behaviour.
- A page that opens a `wss://` connection to any echo endpoint, is backgrounded and resumed, to
  measure the reconnect cadence the phone actually imposes.
- Confirm the proxy terminates TLS and forwards a plain `ws://` upgrade on loopback, with an
  origin the page has.
- **Gate:** if the install or the secure-context requirement fails on the target device, stop —
  no daemon work is justified.

### Phase 1 — WebSocket listener + token auth (the daemon)

- `choreo-transport::ws`: handshake + frame codec (pure, unit-tested), plus the RFC 6455
  accept-key vector test.
- `server/connection/threads/ws.rs`: accept → handshake → `ClientConn` loop with the
  `AwaitingAuth` gate; `WsConnectionWriter` in `writer.rs`.
- Accept thread in `lifecycle.rs`: `--ws-addr` (with a bound-address sender for tests so
  `127.0.0.1:0` works), same slot cap / pre-spawn registration / handle ferry / shutdown probe as
  TCP. Refactor the two-accept-threads ferry so a third does not copy the pattern a third time.
- `TrustDomain` replacing `is_unix`; the capability gate in `handlers.rs`; `Authenticate` request
  in `choreo-proto` (version 9 block amended in place).
- Token store + `pair` CLI + hot-reload watcher (the ACL's watcher is the pattern).
- **Gate:** a raw WS client (the integration tests) can authenticate, attach, stream, and is
  refused without a token, with a bad token, with an unlisted Origin, and after revocation.

### Phase 2 — the PWA itself

- The protocol module (TypeScript generated from `choreo-proto` types via `ts-rs`, or the wasm
  module of §4.7), a MessagePack codec configured for named mode, a connection state machine
  (connect → authenticate → attach → subscribe), reconnect + resume, and an update path for the
  service worker.
- **Gate:** installable on iOS, survives lock/unlock, resumes a streaming turn.

### Phase 3 — in-daemon TLS (only if a reverse proxy is unacceptable)

`rustls` (aws-lc-rs, already in the build via `ureq`) with an operator-supplied certificate chain
and key, no ACME. **This is not a drop-in:** a TLS stream cannot be cloned into the reader and
writer threads, so the connection becomes one socket-owning actor with an event-driven
multiplexer (§4.3 option (c)), or a tokio bridge (§4.3 option (b)). Cost it, do not assume it.

## 6. Decisions needed

- **D1 — TLS termination:** reverse proxy (recommended) or in-daemon `rustls` (Phase 3, coupled to
  D3). Also: does a TLS-terminating proxy's plaintext visibility satisfy the deployment story?
- **D2 — Codec home:** `choreo-transport::ws` (recommended; the wire is then the crate's
  contract, testable in isolation) or a private daemon module.
- **D3 — Threading:** own RFC 6455 subset on cloned plaintext halves (recommended) versus a tokio
  sidecar runtime with `tokio-tungstenite`. The choice is forced if D1 becomes in-daemon TLS.
- **D4 — Token carrier:** first-message `Authenticate` (recommended) versus a
  `Sec-WebSocket-Protocol` value (rejected for the secret: it can be logged by an intermediary).
- **D5 — Browser capability set:** the §4.5 list; specifically whether `AddCredential` (and other
  credential writes) are allowed from a browser while the daemon is unlocked.
- **D6 — Default build:** is the listener compiled in unconditionally (no new dependencies with
  the §4.3(a) design, so the cost is only code size) or behind a `ws` feature? Note the
  `--metrics-addr` precedent: the flag parses in a feature-off build and the daemon refuses to
  start with a clear message.
- **D7 — Token store:** a new TOML file beside `authorized_clients.toml` (recommended; hot-reloaded
  without the command loop) versus the daemon database (needs a command round trip to read).
- **D8 — Frontend language:** TypeScript + generated protocol types, with or without a narrow wasm
  module for `choreo-markdown` (recommended default), versus a full Rust/wasm UI (§4.7). Not a
  transport concern, but it is the one choice Phase 2 cannot defer.

## 7. Deliberately out of scope

- **Web Push / notifications** (APNs/Web Push, service-worker push handling). A separate project;
  it is the only way to reach a closed PWA and shares nothing with this transport.
- **Noise over WebSocket / WebTransport.** Running a Noise handshake in WASM inside the page
  would bring the static-key model to the browser only by placing the key where an XSS can read
  it; and WebTransport is HTTPS/HTTP3-only and has its own certificate story. Not worth it.
- **A hosted relay / "connect my daemon" pairing service.** A reverse proxy or a tunnel is the
  transport answer; a relay is a product and a second trust domain.
- **Server-side session sharing across a browser and a TUI connection** beyond what the protocol
  already does (multiple clients can attach and subscribe today).
- **Multi-user browser accounts.** One token = one client identity; no roles, no per-user state.
- **Changes to the Noise/TCP path.** It stays exactly as it is; the browser is an addition.

## 8. Testing strategy

- **Unit (pure codec, in `choreo-transport::ws`):** RFC 6455 accept-key vectors; request parse
  (good, missing Upgrade, wrong version, oversize headers, malformed key); frame encode/decode —
  masked and unmasked, 7/16/64-bit lengths, fragmentation and continuations, control frames
  interleaved in a fragmented message, close codes, a length above `MAX_FRAME_SIZE` rejected before
  allocation, a text frame rejected, reserved opcodes rejected.
- **Unit (auth gate, in `choreo-daemon`):** the gate's decision function over (state, event);
  token digest compare and store hot-reload policy (torn parse keeps the set; empty file denies);
  `TrustDomain` capability table.
- **Integration (`choreo-daemon/tests/it/`, `#[ignore]`, one `it` binary):** bind
  `--ws-addr 127.0.0.1:0` and read the bound address back, then drive a real **independent WS
  client** — `tungstenite` (already a workspace dep, client `handshake` feature) — so the server
  codec is never tested against itself. Cases: happy path (auth → attach → snapshot → stream);
  refused without token; bad token then close after N; unlisted Origin; a stale version payload
  rejected by the gate; an oversized frame closed without OOM; fragmented inbound message
  reassembled; ping/pong; the `ShuttingDown` flush-then-close ordering; a lagging WS client
  evicted (`Evicted` then close); the slot cap; revocation taking effect on the next connect.
- **No time-based waits in unit tests**; integration tests bound their own connects/drains as the
  existing daemon integration tests do.

## 9. Documentation

- Module docs: `choreo-transport::ws` owns the wire contract (what a WS message carries, the accept
  key, the frame subset) the way `noise` owns its framing; `server/connection/threads/ws.rs` owns
  the accept-to-dispatch path and its gate.
- `ARCHITECTURE.md`: the cross-crate facts only — the trust-domain table gains a Browser row and
  the "Enrollment & transport trust" section says what authenticates a browser and that TLS is
  terminated in front. No per-module detail.
- `README.md`: the security model's transport bullet gains the browser credential and its
  revoke path; the CLI list gains `pair` and `--ws-addr`.
- `choreo-proto/src/frame.rs`: the v9 version block gains the `Authenticate` request paragraph.

## 10. Definition of done

- A browser origin can `wss://` to a reverse proxy in front of the daemon, authenticate with a
  paired token, attach to a session, stream a turn, and survive a reconnect.
- Without a token, with a bad token, with an unlisted Origin, or after revocation, the listener
  refuses and closes — and an unauthenticated peer cannot hold a connection slot past the auth
  deadline.
- The codec is unit-tested against the RFC vectors and integration-tested against an independent
  client; no time-based waits; the full gate (`just pre-commit`) is clean.
- `ARCHITECTURE.md`, `README.md` and the module docs state the trust model and the TLS-termination
  boundary in one place each.
