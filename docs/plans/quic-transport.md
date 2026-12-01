# Plan: QUIC as an additional client↔daemon transport

**Status:** proposed — evaluation complete; **nothing implemented** (no source changes in this
change). The recommendation is *not* "adopt QUIC". It is: run **Phase 0 (measure)** first, then ship
**Phase 1 (writer-queue delivery classes)** and **Phase 2 (reconnect-and-resume)** — both of which are
transport-agnostic and each of which removes one of QUIC's two real selling points here. **Phase 3 (a
QUIC transport)** is conditional on Phase 0's numbers *and* on the identity-model decision in §4, and
the analysis below gives it a low prior.
**Lifecycle:** this is a **design record**. If Phase 3 is adopted, delete this file once the work
lands — nothing written during implementation may reference it (rustdoc, `ARCHITECTURE.md`, `README.md`,
release notes and commit messages must stand on their own). If Phase 0's numbers or the §4 decision
settle the question as a *no*, keep the file and mark it `rejected`, because the reasoning — especially
§4's incompatibility between stream multiplexing and a single Noise cipher state — is not recoverable
from the shipped code.
**Date:** 2026-12-01
**Targets:** `choreo-proto` (delivery-class predicate, the wire figures if Phase 3 proceeds);
`choreo-transport` (the Noise stream's transport-generic seam, and a hypothetical `quic` module);
`choreo-daemon` (`broadcast`, `server/connection/{writer,conn,threads}`); `choreo-client-core`
(`connection/{mod,serve,tcp,unix}`); `ARCHITECTURE.md`, `README.md`.
**Touches:** `choreo-daemon/src/broadcast.rs`, `choreo-daemon/src/server/connection/writer.rs`,
`choreo-client-core/src/connection/{serve.rs,mod.rs}` (Phases 1–2);
`choreo-transport/src/noise/mod.rs` + a new `choreo-transport/src/quic/` (Phase 3 only).

**Line references are as of the commit this was written against.** They are pointers for the
implementer, not contracts; re-derive them before editing.

> **TL;DR.** Choreographr's control plane is one long-lived connection per client — Unix socket
> locally, Noise-encrypted TCP remotely, in-process channels when the GUI hosts an embedded daemon —
> carrying a length-prefixed binary protocol over **one ordered byte stream, one reader thread and one
> writer thread**. QUIC offers two things that genuinely apply to that shape: **independent streams**
> (so a multi-megabyte image stops delaying streamed token deltas) and **connection migration** (so a
> phone changing networks does not kill a session). Everything else QUIC offers either does not apply
> to small, human-rate control messages or is already solved (Noise IK costs one round trip; keepalive
> already keeps an idle connection and its NAT mapping alive). Two findings drive the
> recommendation. First, **the dominant transport is a Unix socket**, where QUIC is strictly worse.
> Second, and decisively: **QUIC's head-of-line relief and Noise are mutually exclusive.** A Noise
> `CipherState` has one nonce sequence, so ciphertexts must reach the peer in the order they were
> encrypted — which is exactly the single ordered stream multiplexing exists to escape. You can have
> QUIC's streams (by replacing Noise with TLS 1.3 raw public keys, which changes the identity model from
> a pinned X25519 key to a signing key and rewrites the ACL/pinning/enrollment surface) or you can have
> Noise on top of a single QUIC stream (which buys migration but *not* stream independence — and
> migration is cheaper to get by making the client reconnect). Fixing HOL at the application layer,
> where the FIFO queue actually is, costs a fraction of either and works on all three transports.

---

## Table of contents

1. [What the transport is today](#1-what-the-transport-is-today)
2. [What QUIC would change](#2-what-quic-would-change)
3. [What it costs](#3-what-it-costs)
4. [The decisive obstacle: one cipher state versus many streams](#4-the-decisive-obstacle-one-cipher-state-versus-many-streams)
5. [Phases](#5-phases)
6. [Decisions needed](#6-decisions-needed)
7. [Deliberately out of scope](#7-deliberately-out-of-scope)
8. [Testing strategy](#8-testing-strategy)
9. [Documentation](#9-documentation)
10. [Definition of done](#10-definition-of-done)

---

## 1. What the transport is today

An inventory, because the argument turns on specifics rather than on the general shape.

| Concern | Today | Where |
|---|---|---|
| Transports | Unix domain socket (default); TCP + Noise IK/XX (`--tcp-addr`); in-process crossbeam channel pair for the embedded daemon | `choreo-client-core/src/connection/{unix,tcp,inproc}.rs`, `ConnectionMode` in `connection/mod.rs` |
| Framing | 4-byte BE length prefix; MessagePack in *named* mode; `MAX_FRAME_SIZE` = **64 MiB** | `choreo-proto/src/frame.rs`, `choreo-proto/src/io/len_prefix.rs` |
| Encryption | AES-256-GCM via `snow`, fragmented at **65518 bytes** of plaintext per Noise message (snow's 65535-byte `MAXMSGLEN` minus tag and continuation header) | `choreo-transport/src/noise/frame.rs` |
| Concurrency | One reader thread + one writer thread per connection; `send_slot` / `recv_slot` turn a second actor into a loud error | `choreo-transport/src/noise/slot.rs` |
| Multiplexing | **Application-level**, over that single stream: sessions, requests, broadcasts all share one queue | `choreo-proto/src/types/{client,daemon}.rs` |
| Outbound queue | One **unbounded, FIFO** per-client channel; byte-lag eviction at 64 MiB/client, 512 MiB daemon-wide | `choreo-daemon/src/broadcast.rs` |
| Timeouts | Per-syscall **stall** (5 s) plus a size-derived whole-message budget at a floor rate of 8 KiB/s; a failed transfer **poisons** the connection (`StreamUnusable`) | `choreo-proto/src/io/policy.rs`, `choreo-transport/src/noise/mod.rs` |
| Liveness | `TCP_NODELAY` + keepalive on both ends, biased toward keeping an idle connection alive | `choreo-transport/src/socket.rs` |
| Recovery | **None.** A dropped connection surfaces as an error; there is no automatic reconnect | `broadcast.rs` ("client-side reconnect is a later phase"), `connection/serve.rs` |
| Identity | Noise IK against a pinned X25519 key (`known_servers.toml`, SSH `known_hosts` model); client keys provisioned out of band into a hot-reloaded `authorized_clients.toml` | `choreo-daemon/src/server/acl.rs`, `choreo-client-core/src/connection/preflight.rs` |

### 1.1 Where a large message sits in front of a small one

The daemon→client direction is one FIFO queue drained by one thread. `DaemonMessageType::Image`
carries raw attachment bytes and is fetched on demand (typically when an image scrolls into view);
a tool result or a snapshot can be megabytes; every streamed delta, status event and cancel
acknowledgement queues behind whatever is being written.

The design already *treats* bulk as a distinct class — one predicate does it:

```rust
// choreo-daemon/src/broadcast.rs
pub(crate) fn counts_toward_client_lag(msg: &DaemonMessage) -> bool {
    !matches!(msg.inner, DaemonMessageType::Image { .. })
}
```

An image is excluded from the per-client lag budget precisely because it is "request-driven and can
be multi-megabyte". That is the same observation QUIC's streams would address, already recorded in
the code, with no mechanism attached to it beyond the lag accounting.

### 1.2 The lossy-network story

Three facts, each independently chosen, together define the mobile experience:

- **Keepalive keeps an idle connection alive** rather than detecting a dead peer quickly, and the
  module docs say so deliberately: "a dropped idle connection is visible … whereas probes are just
  some mobile-radio wakeups."
- **There is no reconnect.** A phone that changes network, or an app that is backgrounded long enough
  for the OS to reap the socket, leaves the user with an error and a manual restart.
- **The stall is a progress bound, not a deadline**, so a slow-but-alive link is tolerated; what
  kills a transfer is a peer that stops moving bytes entirely.

So the mobile pain today is *reconnection*, not congestion control, and not TCP's inability to
migrate — a client that reconnects gets a fresh path regardless of which transport carried the old
one.

---

## 2. What QUIC would change

| QUIC property | Applies here? | Reasoning |
|---|---|---|
| **Independent streams** (no transport-level HOL) | **Yes — the only strong case** | One ordered stream means a 20 MB `Image` delays streamed deltas and tool events behind it. Independent streams would let interactive traffic bypass bulk. But see §4: this is only reachable by dropping Noise, and the app-level FIFO queue would have to be split by class anyway. |
| **Connection migration** (connection IDs survive address changes) | **Yes, for mobile; but Phase 2 is the cheaper route** | A Wi-Fi↔cellular change or NAT rebind survives without a full reconnect. A reconnect is one Noise IK round trip against a pinned key — the cost QUIC's migration saves is small once reconnect exists at all. |
| Handshake latency / 0-RTT | **Marginal** | Noise IK is already 1-RTT, and the payload after the handshake is small. 0-RTT would help a repeated cold start by one round trip — invisible on anything but a very high-RTT link. |
| Better loss recovery / BBR | **Marginal** | Control traffic is small and human-rate. There is no bulk data path whose throughput is congestion-control-bound; the one bulk case (`Image`) is a few MB fetched on demand. |
| Encryption and authentication built in | **A cost, not a benefit** | The trust model is a pinned X25519 key plus an ACL of client X25519 keys. TLS 1.3 authenticates with a *signature* key, so the pin cannot be reused as-is (§4). |
| Stream resets / idle timeout replacing the stall model | **A simplification, not a saving** | The stall/`message_budget`/poison design exists because a blocking socket write can wedge and a desynced byte stream is unrecoverable. QUIC's per-stream reset and connection idle timeout make all of it unnecessary — which means *replacing* it, and every test in `choreo-transport/tests/it/data_plane/`, not porting it. |

The honest summary: **two of six properties apply, and both have a cheaper transport-agnostic fix.**

---

## 3. What it costs

### 3.1 The transport-specific design surfaces a QUIC path must re-earn

Every item below is a deliberate invariant with rationale in the module docs. None of it ports; each
needs a QUIC analogue designed from scratch and tested against a peer that lies:

- The **single-sender / single-reader slots** (`noise/slot.rs`). QUIC gives many streams per
  connection, so the slot's "one actor, or a loud `ConcurrentAccess` error" rule must be re-expressed
  per stream — and the daemon's one-reader/one-writer-per-connection shape becomes one
  reader-or-writer per *stream*, which is a structural change in `server/connection/threads/`.
- The **stall + whole-message budget + `StreamUnusable` poison** (`noise/mod.rs`, `io/policy.rs`).
- The **lag-eviction** policy (`broadcast.rs`): unbounded per-client queue, byte counters, the
  notify-before-EOF `ShuttingDown`/`Evicted` protocol, and the stall-driven reap of a wedged writer.
  The *policy* is transport-agnostic; the writer sink that implements it is not.
- The **wire figures published as a contract** (`choreo_transport::noise::wire`, re-exported so a peer
  or test frames by the values the crate actually writes).
- **`tune_control_socket`** (`NODELAY` + keepalive) becomes meaningless; its QUIC replacement is an
  idle timeout and PING policy, i.e. a different knob with a different default.

### 3.2 The runtime mismatch

The daemon is deliberately **thread-only**; its only tokio runtime lives in the `choreo-content`
sidecar (`choreo-blockchain`). This constrains the library choice:

- **`quinn`** is tokio-based (`quinn` and `quinn-proto` already appear in `Cargo.lock`, transitively
  via `reqwest` and the optional blockchain feature — but that does not make it free, it makes it
  feature-gated and unused here). Adopting it means either a tokio runtime inside the daemon's
  control plane, or a bridge thread per connection: strictly worse than the current blocking design.
- **`quiche`** (Cloudflare) is synchronous and would fit the thread model — at the cost of a
  BoringSSL build across every shipped target, including RISC-V/MIPS Linux, Termux/Android and the
  iOS build.

Neither is a drop-in. The choice is a design decision, not a dependency bump (§6 D3).

### 3.3 Targets and packaging

The workspace ships `x86_64`/`aarch64` Linux, macOS, FreeBSD, Windows, Android, iOS and two
builder-assisted Linux targets (RISC-V, MIPS32). A TLS stack with a C or assembly crypto backend is
the single most likely thing to break those builds, and it becomes a **hard** dependency of the
control plane — currently the one part of the system with no `aws-lc`/BoringSSL exposure at all.

### 3.4 Two transports, and a network that may refuse the new one

UDP is sometimes blocked or throttled (corporate networks, some carriers, some hotel networks).
Any QUIC path therefore needs **TCP fallback plus a happy-eyeballs-style race**, which is two
transports to keep in step forever. Choreographr's failure mode for a blocked UDP path today is
nothing at all — the TCP path works.

### 3.5 Wire-protocol impact

None required for Phases 1–2: delivery classes are a daemon-side scheduling change and a reconnect is
the existing `AttachSession` + snapshot path replayed. A QUIC transport would add a
`ConnectionMode` variant and a handshake preamble byte, changing the wire — which per AGENTS.md is
free to do on the current unreleased version, recorded in `choreo-proto/src/frame.rs`'s version block
(currently v9).

---

## 4. The decisive obstacle: one cipher state versus many streams

This is the finding that makes the cost/benefit lopsided, so it is worth stating precisely.

QUIC's head-of-line relief comes from **many independent ordered streams inside one connection**. To
use it, the daemon would put different delivery classes on different streams.

Noise does not permit that. A Noise `CipherState` is an AEAD with a single nonce sequence: message
`n` must be decrypted after message `n-1`, on both directions independently but each in one global
order. `snow`'s `TransportState` is exactly this, which is why `NoiseStream` takes a
`send_slot`/`recv_slot` and refuses a second concurrent actor — not as a convenience, but because two
senders would interleave fragments of different logical messages and the receiver could not
reassemble either.

Two ciphertexts encrypted on two QUIC streams can arrive in the opposite order from the one they were
encrypted in. So a multiplexed transport **destroys the ordering a Noise cipher requires**. The three
ways out:

| Option | HOL relief | Identity model | Cost |
|---|---|---|---|
| **(a)** QUIC + TLS 1.3 with raw public keys (RFC 7250) | **Yes** | **Replaced.** TLS authenticates with a signature key (Ed25519/ECDSA/RSA); a pinned X25519 key cannot sign. A second identity type enters `authorized_clients.toml`, `known_servers.toml`, `acl-add`, `pubkey`, the TUI enrollment flow and the preflight checks. | Highest. A security-model change, not a transport change. |
| **(b)** QUIC as a single-stream carrier, Noise layered on top | **No** — the one stream is the same ordered byte stream TCP gave us | Preserved exactly | Medium, and buys only migration — which Phase 2 delivers for less. |
| **(c)** Stay on TCP, split the application queue by class | **Most of it** — a small message no longer waits behind a started multi-MB frame, and never behind *queued* bulk at all | Unchanged | Lowest. Phase 1. |

Option (c)'s only real limitation versus (a) is that a bulk frame **already partially written** cannot
be preempted: the remaining fragments of that one message must finish first (at most 64 MiB, and in
practice a few MB for an image; the per-client lag cap already bounds the queue). Preemption is worth
a bounded multi-megabyte delay on one low-priority fetch, not a rewritten trust model.

**Conclusion.** QUIC's headline benefit is reachable only through option (a), and option (a) is a
change to how Choreographr authenticates peers — the part of the system §1 lists as the most carefully
specified. That is out of proportion to a latency problem that has not yet been measured.

---

## 5. Phases

Ordered so that each phase is independently useful and Phase 3 remains optional throughout.

### Phase 0 — measure head-of-line delay (the gate)

**Goal:** establish whether the problem is real before designing anything. There is currently no
measurement at all — no metric, no log line — that says how long a delta waits behind a large frame.

**Work:**
- Record, on the writer thread, the **queue residence time** of each message (enqueue → dequeue) and
  the **send duration**, keyed by delivery class (`Image` vs everything else). The counters already
  exist in the right place: `counts_toward_client_lag` is the classifier, `SubscriberSink::enqueue`
  is the timestamp site, and the writer loop is the dequeue site.
- Expose it as a histogram under the existing `metrics` feature (Prometheus/OpenMetrics, off by
  default in `choreo-daemon/src/metrics.rs`) rather than a new mechanism. **Do not** log per-message
  payloads or sizes above a coarse bucket — AGENTS.md forbids payload logging, so record class,
  duration and a size bucket only.
- Also record **time-to-first-fragment** for the interactive class after a bulk message was dequeued,
  which is the number that would justify or kill Phase 3.

**Data to collect from a realistic session:** a TUI or GUI client attached to a session that fetches
several images while a run streams output, over both the local socket and a TCP/Noise path with
induced latency.

**Decision gate:** if interactive-class residence time stays under ~a frame's worth of stall (tens of
milliseconds) even with images in flight, **the QUIC case in §2 collapses to migration only** — which
Phase 2 covers — and this plan terminates at Phase 2 with Phase 3 marked rejected.

**Tests:** unit tests for the histogram bucketing and for the class predicate; nothing time-based
(Test Discipline forbids sleeps in `src/` tests — feed the classifier and the bucketing function
directly).

### Phase 1 — split the outbound queue by delivery class

**Goal:** give the interactive class a path around queued bulk, on **all three transports**, without
touching the wire or the crypto.

**Design:**
- Introduce one classifier in `choreo-proto` beside `MessageKind`, so the daemon and the client agree
  on what "bulk" means and the definition cannot drift:

  ```rust
  pub enum DeliveryClass { Interactive, Bulk }
  pub fn delivery_class(msg: &DaemonMessage) -> DeliveryClass
  ```

- `SubscriberSink` gains a **second** unbounded channel for `Bulk`, sharing the existing
  `bytes_in_flight` counter (one counter, two queues — the lag budget is about memory, not class).
  `counts_toward_client_lag` is then *derived*: `delivery_class(msg) == DeliveryClass::Interactive`,
  keeping the current behaviour exactly.
- The writer thread drains with `select_biased!`, interactive arm first, with a **starvation guard**:
  after N consecutive interactive messages it takes one pending bulk message. Anti-starvation is
  mandatory — without it a busy stream starves every image fetch for the life of a run.
- The **drain-before-stop** rule must be preserved: `ShuttingDown`/`Evicted` are flushed first, then
  both queues are drained for accounting (the existing post-loop drain loop doubles over both).
- **Ordering within a class is preserved; across classes it is not.** That is only sound for messages
  that are order-independent, which is why `Image` is the right first and initially *only* member of
  `Bulk`: it echoes the `session_id`/`turn_id`/`ImageKey` of its own request and the client fetches on
  demand, so a reordering cannot corrupt state. Any future member of `Bulk` must be argued to the same
  standard and documented on the classifier.

**Sites:** `choreo-daemon/src/broadcast.rs` (sink shape, both counters' balance paths),
`choreo-daemon/src/server/connection/writer.rs` (the drain loop, `send_to_writer`,
`register_client_writer`), `choreo-daemon/src/server/connection/{conn,reply}.rs` (whichever call sites
construct a sink), `choreo-proto/src/types/daemon.rs` (the classifier).

**Tests:** unit tests for the classifier and for the bias/starvation-guard decision function (a pure
function of queue depth + consecutive-interactive count, like the cache-warm policy — no I/O);
integration tests in `choreo-daemon/tests/it/` that push a bulk message and assert an interactive
message enqueued *after* it is written first, and that a bulk message is eventually written under a
saturating interactive stream.

### Phase 2 — reconnect and resume

**Goal:** make a dropped connection recoverable, which is the actual mobile failure today and the
prerequisite for any migration story.

**Design:**
- Client-side reconnect loop in `choreo-client-core/src/connection/serve.rs`: on a transport error,
  reconnect with exponential backoff plus jitter, bounded to a documented ceiling, and **re-attach**
  every session the UI had open (`AttachSession`, which returns the full snapshot). Resume is the
  existing attach path, not a new mechanism — no wire change.
- Distinguish the **terminal** errors (`Evicted`, `ShuttingDown`, a handshake/pin failure) from the
  transient ones. A changed server key must still fail loudly with the pinned key and re-pair
  guidance; a reconnect must never paper over a trust failure.
- Surface reconnect state in the front-end (TUI/GUI) so a backgrounded app shows "reconnecting"
  rather than a stalled view.
- The daemon side already does the right thing: a died client is reaped by keepalive and its slot
  released.

**Tests:** integration tests with a real socket: kill the daemon, restart, assert the client
re-attaches and the transcript reconciles via the snapshot; assert a pin mismatch is *not* retried.

### Phase 3 — a QUIC transport (conditional; expected to be rejected)

**Gate:** Phase 0 shows interactive latency materially harmed by bulk *and* Phase 2 is shipped *and*
the §4 identity decision (D2) selects option (a) or (b).

**If adopted, the shape:**
- New `choreo-transport/src/quic/` beside `noise/`, and a `ConnectionMode::Quic { addr, server_pk }`
  variant — the `ConnectionMode` seam and the `threads/{unix,tcp,embedded}.rs` triad are the cheap
  parts of this change.
- Option (a) (streams): TLS 1.3 raw public keys, a new signing identity alongside X25519, mapped
  through the ACL/pin/enrollment surface, one QUIC stream per `DeliveryClass`. This is a
  **security-model** change and needs its own design record before any code.
- Option (b) (carrier): the enabling refactor is making `NoiseStream` generic over a small
  `ControlIo` trait (`Read + Write + shutdown + set_read_timeout`) instead of holding a `TcpStream`
  concretely — a worthwhile refactor on its own merits, since it is what makes the transport testable
  over any duplex pipe.
- TCP and Unix remain, permanently, as the fallback for a network that drops UDP.

---

## 6. Decisions needed

1. **D1 — Is HOL a measured problem?** (Phase 0's gate.) Recommendation: measure before designing;
   ship Phase 1 on its own merits if the queue split is cheap and correct, even if the measurement is
   inconclusive, because the ordering argument for `Image` is already made in the lag carve-out.
2. **D2 — If QUIC is pursued, which identity option?** (a) TLS raw public keys with a new signing
   identity — the only path to stream multiplexing, and a trust-model change; (b) QUIC as a
   single-stream Noise carrier — preserves the model, buys migration only; (c) none. Recommendation:
   (c) now, revisit only if Phase 0 surprises us.
3. **D3 — If QUIC is pursued, which library?** `quinn` (tokio inside a thread-only daemon) versus
   `quiche` (synchronous, BoringSSL on every target including RISC-V/MIPS/iOS). Recommendation:
   neither until D1 and D2 are answered; if both point at QUIC, prefer the synchronous one for the
   threading model and weigh the build cost against §3.3.
4. **D4 — Does the TUI's reconnect UX belong in this plan or its own?** Recommendation: its own plan
   if Phase 2 grows past a reconnect loop plus an indicator; keep the transport mechanics here.

---

## 7. Deliberately out of scope

- **QUIC to LLM providers.** Providers speak HTTP/1.1 and SSE; HTTP/3 support at the provider is not
  something this workspace controls, and `ureq` is synchronous by design. No work.
- **Replacing the Unix socket with QUIC on loopback.** Strictly worse: extra crypto in userspace,
  extra syscalls, and it loses the peer-credential semantics a local socket gives.
- **The embedded in-process transport.** It moves Rust values over a crossbeam channel and never
  becomes bytes. Nothing to gain.
- **Replacing Noise with TLS on TCP.** Same identity-model cost as §4 option (a) with none of the
  stream benefit, since a single TCP stream is the constraint.
- **Changing the 64 MiB `MAX_FRAME_SIZE`** or the 65518-byte fragment size to suit QUIC's ~1200-byte
  datagrams. QUIC does its own segmentation; the Noise fragment size is dictated by `snow`'s
  `MAXMSGLEN`, not by the link MTU, and is correct as it stands.
- **A general-purpose stream scheduler** (weighted fair queueing, priorities with quotas). One
  two-class split with a starvation guard is the right size for one bulk variant; do not build a
  scheduler framework for it.

---

## 8. Testing strategy

Per the workspace's Test Discipline:

- **Unit** (`src/` `#[cfg(test)]`, deterministic, no time-based waits): the `DeliveryClass`
  classifier; the bias/starvation-guard decision as a **pure function** of (interactive depth, bulk
  depth, consecutive-interactive count), in the shape `cache_warm/policy.rs` already uses; the
  histogram bucketing for Phase 0's metrics.
- **Integration** (`choreo-daemon/tests/it/<name>.rs` plus a `mod <name>;` in `tests/it/main.rs`,
  `#[ignore]`, huge-stack thread): the two-queue writer's real ordering behaviour over a
  `UnixStream::pair()` full pipeline; bulk-behind-interactive and interactive-behind-bulk; the
  drain-before-stop protocol with both classes non-empty; Phase 2's kill-and-reconnect with snapshot
  reconciliation; a pin mismatch that must not be retried.
- **No fixed ports**: bind `127.0.0.1:0` for Phase 2's daemon-restart tests (nextest's process-per-test
  model does not isolate ports).
- **Correctness loads, not timings**: assert *ordering* and *eventual delivery*, never a latency
  threshold — a timing assertion on a shared CI box is a flake generator. Phase 0's numbers come from
  a manual measurement run, recorded in this file, not from a test.

---

## 9. Documentation

- **Phase 0/1:** in-source only. `broadcast.rs`'s module header owns the two-queue policy and states
  the starvation guard and the cross-class ordering caveat; `writer.rs`'s module header owns the
  biased drain and the preserved drain-before-stop rule; the classifier's rustdoc owns the argument
  for which variants may be `Bulk`. No `ARCHITECTURE.md` edit — this stays inside `choreo-daemon` and
  `choreo-proto`'s type surface, and `ARCHITECTURE.md`'s Data flow section already refers to
  `broadcast.rs` for the delivery policy rather than restating it.
- **Phase 2:** `choreo-client-core/src/connection/serve.rs`'s module header owns the reconnect/backoff
  contract and the terminal-versus-transient classification. `ARCHITECTURE.md`'s data-flow section
  gets a **one-line** change only if the client↔daemon connection is described as non-reconnecting
  there (verify; if it is, correct it rather than appending a paragraph).
- **Phase 3, if it ever happens:** a `choreo-transport/src/quic/` module header in the same shape as
  `noise/mod.rs`, and an `ARCHITECTURE.md` edit to the security model — which is the crossing line
  that earns a markdown change.
- Commit messages carry the release notes (`perf`/`refactor` for Phase 1, `feat` for Phase 2), written
  as user-facing prose.

---

## 10. Definition of done

**Phase 0:** writer-thread queue residence and send duration are measurable per delivery class under
the existing `metrics` feature; one documented measurement run over a local socket and a
latency-induced TCP path; a recorded go/no-go on Phase 3.

**Phase 1:** `DeliveryClass` lives in `choreo-proto`; `counts_toward_client_lag` is derived from it (no
second definition); `SubscriberSink` carries two queues over one byte counter; the writer drains
interactive-first with a starvation guard and still flushes `ShuttingDown`/`Evicted` ahead of
everything and drains both queues for accounting; unit + integration tests cover bias, starvation and
drain-before-stop; `just pre-commit` green.

**Phase 2:** a client reconnects and re-attaches open sessions after a daemon restart (integration
test); a pin mismatch and an `Evicted` remain terminal and loud; the front-end shows reconnect state;
`just pre-commit` green.

**Phase 3:** either rejected with Phase 0's numbers recorded in this file, or preceded by its own
identity-model design record and gated on §6 D2 — **not** started as part of this plan.
