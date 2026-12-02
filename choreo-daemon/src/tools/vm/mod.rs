//! The `run_riscv` tool: compile-and-run in a `ckb-vm` RISC-V sandbox, with
//! the guest's ecalls dispatched back into the live [`ToolRegistry`].
//!
//! The guest is supplied as exactly one of inline Rust `source` (compiled here
//! with the generated `#![no_std]` boilerplate prepended, then run), a
//! pre-compiled base64 `program`, or a `program_path` to an ELF on disk.
//!
//! **Isolation.** The machine is a single-hart RISC-V `DefaultMachine` over flat
//! memory with the A (atomic) extension disabled. It has no host syscall
//! passthrough: the only host effect a guest can have is the choreographr ABI
//! (`TOOL_CALL`, `WRITE`, `BATCH_TOOL_CALL`, and Linux `EXIT`), so the guest
//! cannot read the host's memory, files, environment, or clock directly. Every
//! effect it does have goes through a tool in the registry — and the syscall
//! handler hands those calls the *caller's* `x_credentials`, `working_dir`, and
//! `ToolContext`, so a guest's tool calls run with the same authority as the host
//! agent's own (the reason [`RunRiscV`] is a manual [`Tool`] impl:
//! `define_tool!` forwards neither `x_credentials` nor the call's context).
//!
//! Dispatch is by registry name and ignores tool-group state: group gating is a
//! *discovery* mechanism for the model's API `tools` array, not access control,
//! so a guest can reach every registered tool.
//!
//! **Bounds.** Guest `WRITE` output is charged against the shared
//! [`MAX_TOOL_OUTPUT_BYTES`](crate::tools::MAX_TOOL_OUTPUT_BYTES) budget at the
//! syscall (accumulated and streamed copies alike), so a chatty guest cannot
//! flood the transcript or the live view; the VM's address space and cycle
//! budget are [`DEFAULT_VM_MEMORY`]/[`DEFAULT_MAX_CYCLES`] (4 MiB is ckb-vm's
//! own hard cap), both overridable per call within their validation bounds.
//!
//! **Compilation.** A `source` guest is built by three host subprocesses —
//! `rustfmt` (best-effort: any failure falls back to the source as given), a
//! `rustc +stable --version` probe, and the real `rustc` build with the linker it
//! spawns — and all three run through the shared
//! [`run_child`](super::child::run_child) primitive under one [`RunControl`].
//! Each step has its own ceiling ([`compile::VM_COMPILE_BUDGET`] for the build,
//! [`compile::RUSTC_PROBE_BUDGET`] and [`compile::RUSTFMT_BUDGET`] for the two
//! helpers) clamped to what the call has left, so the whole sequence runs under
//! one call budget and the build inherits what the two helpers did not spend.
//! Every step honours the call's cancel signal and is stopped as a whole process
//! group — so a cancelled or over-budget `run_riscv` leaves neither a compiler nor
//! a linker behind.
//!
//! The three run **in sequence under one signal**, which is why the cancel has to
//! be sticky: a wakeup consumed by `rustfmt` is gone for the build. The latch is
//! re-read before each child starts — [`run_child`](super::child::run_child)'s
//! pre-spawn gate for the children themselves, and
//! [`compile::ensure_not_cancelled`] at the sequence's boundaries — so a call
//! cancelled while the source was being formatted never reaches the compiler at
//! all, and every cancel in the sequence reports the same `compilation was
//! cancelled` text ([`cancelled_message`](super::run::cancelled_message)) rather
//! than a compile failure the user did not cause. The gate is a boundary check,
//! not a discriminator: a spawn that refused to start says so itself
//! ([`SpawnError::Cancelled`](super::child::SpawnError::Cancelled), or
//! [`SpawnError::OutOfTime`](super::child::SpawnError::OutOfTime) for a budget the
//! call had already spent), so no step here re-reads the latch after a failure to
//! work out whether the failure was really a cancel.
//!
//! **Layout.** [`boilerplate`] assembles the guest source, [`compile`] drives the
//! host subprocesses that build it, and [`syscall`] is the ecall handler that
//! dispatches guest tool calls; this module owns the tool itself — its input, the
//! VM run loop, and the memory and heap bounds.

mod boilerplate;
mod compile;
mod syscall;

pub(crate) use compile::VM_COMPILE_BUDGET;
#[cfg(feature = "test-utils")]
pub use compile::format_rust_source_for_test;

use super::run::RunControl;
use crate::tools::{
    MAX_TOOL_OUTPUT_BYTES, Tool, ToolExecError, ToolOutput, ToolRegistry, context::ToolContext,
    finish_tool_output_sanitized, tool_err, tool_ok,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use choreo_keystore::ServiceCredential;
use choreo_sanitize::{ByteBudget, TRUNCATION_MARKER};
use ckb_vm::Bytes;
use ckb_vm::machine::VERSION2;
use ckb_vm::{
    CoreMachine, DefaultCoreMachine, DefaultMachineBuilder, DefaultMachineRunner, FlatMemory,
    ISA_B, ISA_IMC, ISA_MOP, SupportMachine, TraceMachine, registers,
};
use compile::{compile, format_rust_source};
use crossbeam_channel;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;
use syscall::ChoreographrSyscall;
use tracing::{error, info};

/// Arguments for `run_riscv`. The guest is supplied as exactly one of inline
/// Rust `source`, a pre-compiled base64 `program`, or a `program_path` to a
/// pre-compiled ELF on disk.
#[derive(Default, Deserialize, Serialize, JsonSchema)]
pub struct RunRiscVInput {
    /// Inline Rust source to format and compile before running.
    pub source: Option<String>,
    /// A pre-compiled guest program, base64-encoded.
    pub program: Option<String>,
    /// Path to a pre-compiled guest ELF on disk (read with a 4 MB cap).
    pub program_path: Option<String>,
    /// Arguments passed to the guest, exposed to it via the injected `args()`.
    pub args: Option<Vec<String>>,
    /// Instruction-count budget before the VM is stopped (default 10M).
    pub max_cycles: Option<u64>,
    /// Flat guest memory size in bytes; capped at ckb-vm's 4 MB maximum.
    pub memory_size: Option<usize>,
}

/// Default VM memory size in bytes — currently 4MB, the hard cap of ckb-vm.
///
/// This is intentionally tied to `ckb_vm::RISCV_MAX_MEMORY` rather than a
/// literal: ckb-vm 0.24.15 (the latest release on crates.io, and what the
/// lockfile pins) defines `RISCV_MAX_MEMORY = 4 << 20` in the
/// `ckb-vm-definitions` crate and enforces it in two places that we cannot
/// work around:
///
/// 1. `FlatMemory::new_with_memory` **asserts** `memory_size <= RISCV_MAX_MEMORY`
///    (ckb-vm/src/memory/flat.rs) — a larger size would panic, not error.
/// 2. Every load/store goes through `get_page_indices`, which rejects
///    `addr_end > RISCV_MAX_MEMORY` (ckb-vm/src/memory/mod.rs) — even a
///    hand-built machine could not address memory beyond 4MB.
///
/// So 4MB is the largest VM this dependency can construct; raising it to
/// 16MB requires a ckb-vm release with the cap removed (upstream `develop`
/// has refactored this, but 0.24.15 — the latest published — still carries it).
/// Keeping the default and the validation bound on the upstream constant
/// means the tool follows automatically if the dependency is ever upgraded.
const DEFAULT_VM_MEMORY: usize = ckb_vm::RISCV_MAX_MEMORY;

/// Default cycle budget for the VM.
///
/// 10M gives ~10x headroom over the previous 1M default, which was too
/// small in practice: real guest workloads (git-pull reports, large tool
/// outputs) routinely needed 700K-1.7M cycles, and line-heavy responses
/// pushed past 5M.  A spinning `loop {}` still trips the cap in roughly a
/// second of wall clock (the interpreter is the bottleneck), so 10M keeps
/// runaway guests bounded while leaving room for legitimate I/O-heavy
/// programs.  Kept as a constant so the machine constructor, the
/// invocation description, and the schema text all agree on the default.
const DEFAULT_MAX_CYCLES: u64 = 10_000_000;

/// Compute heap bounds for a guest VM with the given `memory_size`.
///
/// The heap sits between a fixed 256 KB offset and a 64 KB guard below
/// the stack (stack occupies the top quarter of memory).  Returns
/// `(heap_base, heap_size)` where both are in bytes and `heap_size` may
/// be zero when memory is too small to accommodate the layout.
fn compute_heap_bounds(memory_size: usize) -> (u64, u64) {
    let stack_base = memory_size - memory_size / 4;
    let heap_base: usize = 256 * 1024;
    let heap_end = stack_base.saturating_sub(64 * 1024);
    let heap_size = heap_end.saturating_sub(heap_base);
    (heap_base as u64, heap_size as u64)
}

/// Read a pre-compiled RISC-V ELF from disk for the `program_path` input.
///
/// The VM's flat memory is capped at `ckb_vm::RISCV_MAX_MEMORY` (4MB in
/// ckb-vm 0.24.14), so an ELF larger than that can never load — reject it
/// up front with a clear message rather than reading a pathological file
/// into RAM and failing later with a confusing loader error. Returns a
/// domain error string on failure.
fn read_program_file(path: &str) -> Result<Vec<u8>, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot read program file '{path}': {e}"))?;
    if meta.len() > ckb_vm::RISCV_MAX_MEMORY as u64 {
        return Err(format!(
            "program file '{path}' is {} bytes; max supported is {} bytes (ckb-vm RISCV_MAX_MEMORY)",
            meta.len(),
            ckb_vm::RISCV_MAX_MEMORY
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("cannot read program file '{path}': {e}"))?;
    info!(
        path,
        size = bytes.len(),
        "loaded pre-compiled program from disk"
    );
    Ok(bytes)
}

fn run_riscv_impl(
    input: &RunRiscVInput,
    x_credentials: Option<&ServiceCredential>,
    working_dir: Option<&Path>,
    write_tx: Option<crossbeam_channel::Sender<Vec<u8>>>,
    registry: Arc<ToolRegistry>,
    ctx: Option<&crate::tools::context::ToolContext>,
) -> ToolOutput {
    // The three host subprocesses below (rustfmt, the rustc probe, rustc) run
    // under this call's budget and cancel signal, resolved once from the
    // dispatching context. The nested context derived further down is a
    // different thing: it belongs to the guest's own tool calls, which run inline
    // inside this one, and it must not be confused with the dispatch of this
    // call's children.
    let run = RunControl::from_context(ctx, VM_COMPILE_BUDGET);

    // Format the user's Rust source with rustfmt before compiling.
    // When rustfmt is unavailable or the file is already well-formatted the
    // output is identical to the input — the fallback is invisible.
    let formatted_source: Option<String> =
        input.source.as_ref().map(|s| format_rust_source(s, run));

    // Source to hand to rustc — prefer the formatted version, fall back to
    // the original if formatting failed or was skipped.
    let compile_source: Option<&str> = formatted_source.as_deref().or(input.source.as_deref());

    let target = "riscv64imac-unknown-none-elf";
    let compile_cmd = format!(
        "rustc +stable --target {target} -C opt-level=2 -C target-feature=+b,-a --edition 2024 --color always"
    );

    let elf = match (
        compile_source,
        input.program.as_deref(),
        input.program_path.as_deref(),
    ) {
        (Some(source), None, None) => {
            // Show the compile command in the streaming output so the user
            // knows what's being run.
            if let Some(ref tx) = write_tx {
                let _ = tx.send(format!("$ {compile_cmd}\n").as_bytes().to_vec());
            }

            match compile(source, run) {
                Ok(elf) => elf,
                Err(e) => {
                    return tool_err(format!("$ {compile_cmd}\n{e}"));
                }
            }
        }
        (None, Some(program_b64), None) => match BASE64.decode(program_b64) {
            Ok(elf) => elf,
            Err(e) => {
                return tool_err(format!("base64 decode error: {e}"));
            }
        },
        (None, None, Some(path)) => match read_program_file(path) {
            Ok(elf) => elf,
            Err(e) => return tool_err(e),
        },
        (None, None, None) => {
            return tool_err("either 'source', 'program', or 'program_path' is required");
        }
        _ => {
            return tool_err("provide only one of 'source', 'program', or 'program_path'");
        }
    };

    let memory_size = input.memory_size.unwrap_or(DEFAULT_VM_MEMORY);
    if !memory_size.is_multiple_of(4096) {
        return tool_err("memory_size must be a multiple of 4096");
    }
    if memory_size < 512 * 1024 {
        return tool_err("memory_size must be at least 512KB");
    }
    // ckb-vm's FlatMemory asserts memory_size <= RISCV_MAX_MEMORY (4MB in
    // 0.24.14) — going over would panic inside the dependency instead of
    // returning a clean error, so we validate against the same bound here.
    if memory_size > ckb_vm::RISCV_MAX_MEMORY {
        return tool_err("memory_size cannot exceed 4MB (ckb-vm RISCV_MAX_MEMORY)");
    }

    let (output_tx, output_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
    // One-shot truncation signal from the guest-WRITE syscall: the runner
    // reads it after the machine exits to decide whether the finish footer
    // carries the `...[truncated]` marker (see the syscall struct docs).
    let (trunc_tx, trunc_rx) = mpsc::channel::<()>();
    // The VM's syscall owns a context derived from the dispatching call's: a
    // guest's tool call is part of that call, so it must see the same cooperative
    // cancel flag, budget and deadline, and it must not hold a second cancel
    // receiver (that would split the parent's wakeup). The latched-only copy it
    // does get is what lets a guest child refuse to start on a cancelled call.
    let nested_ctx = ctx.map(crate::tools::context::ToolContext::for_nested_call);
    let syscall = ChoreographrSyscall {
        registry,
        x_credentials: x_credentials.cloned(),
        working_dir: working_dir.map(std::path::Path::to_path_buf),
        output_tx,
        write_tx,
        ctx: nested_ctx,
        budget: ByteBudget::new(MAX_TOOL_OUTPUT_BYTES),
        trunc_tx,
    };

    // Single-hart VM: there is only one instruction stream, so the RISC-V A
    // (atomic) extension has no real concurrency semantics to offer. Guests
    // are compiled with `-C target-feature=+b,-a`, so any `core::sync::atomic`
    // read-modify-write op (e.g. `AtomicU32::fetch_add`) is rejected by LLVM
    // at compile time. Leaving A out of the ISA mask keeps the runtime decode
    // surface in sync with what the compiler can emit and shrinks the
    // untrusted instruction surface.
    let core = DefaultCoreMachine::<u64, FlatMemory<u64>>::new_with_memory(
        ISA_IMC | ISA_B | ISA_MOP,
        VERSION2,
        input.max_cycles.unwrap_or(DEFAULT_MAX_CYCLES),
        memory_size,
    );

    let machine = DefaultMachineBuilder::new(core)
        .syscall(Box::new(syscall))
        .instruction_cycle_func(Box::new(ckb_vm::cost_model::estimate_cycles))
        .build();

    let mut trace = TraceMachine::new(machine);

    let args_list: Vec<Bytes> = input
        .args
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(Bytes::from)
        .collect();

    if let Err(e) = trace.load_program(&Bytes::from(elf), args_list.iter().map(|b| Ok(b.clone()))) {
        return tool_err(format!("failed to load program: {e}"));
    }

    // The CKB-VM does not set A0/A1 registers before jumping to _start.
    // Set them explicitly so the guest's _start can read argc from a0 and
    // argv from a1 (the stack has already been laid out by initialize_stack
    // with [argc, argv[0], ..., NULL] starting at SP).
    let arg_count = args_list.len() as u64;
    // SP is a fixed constant within the fixed-size register file; fallback unreachable.
    let sp = trace
        .registers()
        .get(registers::SP)
        .copied()
        .unwrap_or_default();
    trace.set_register(registers::A0, arg_count);
    trace.set_register(registers::A1, sp + 8);

    // The host passes heap bounds to the guest via A2 (heap_base) and A3
    // (heap_size).  memory_size is already in scope from earlier.
    let (heap_base, heap_size) = compute_heap_bounds(memory_size);
    trace.set_register(registers::A2, heap_base);
    trace.set_register(registers::A3, heap_size);

    info!(
        memory_size,
        max_cycles = input.max_cycles.unwrap_or(DEFAULT_MAX_CYCLES),
        "starting VM"
    );

    match trace.run() {
        Ok(exit_code) => {
            let cycles = trace.machine.cycles();
            info!(exit_code, cycles, "VM finished successfully");
            // Drop the trace machine first so the ChoreographrSyscall sender is
            // closed before we drain the receiver.  This lets us use a
            // blocking recv() loop that terminates deterministically.
            drop(trace);

            // The syscall fired the one-shot channel the first time guest
            // WRITE output was cut at the byte budget. The marker then rides
            // in the finish footer (finish_tool_output reserves room for the
            // tail inside the budget), so the body stays at MAX_TOOL_OUTPUT_BYTES
            // while the truncation and the exit signal stay visible.
            let truncated = trunc_rx.try_recv().is_ok();
            let out_str = String::from_utf8_lossy(&drain_vm_output(&output_rx)).to_string();

            // The guest output is already capped at MAX_TOOL_OUTPUT_BYTES by
            // the WRITE syscall, so `finish_tool_output` is a no-op on the
            // body — but it still guarantees the bound if that cap ever
            // changes, and it reserves room inside the budget for the exit
            // footer (and the truncation marker, when output was cut) so the
            // signal always survives — including the transcript re-cap in
            // `record_tool_completion`. `finish_tool_output_sanitized`
            // sanitizes the raw guest output *before* the cap (the guest is
            // untrusted and can emit Cf-heavy bytes that expand on escaping);
            // without it, the re-cap would cut the footer off the transcript.
            let footer = if truncated {
                format!(
                    "{TRUNCATION_MARKER}\n[VM: exited with code {exit_code} in {cycles} cycles]"
                )
            } else {
                format!("[VM: exited with code {exit_code} in {cycles} cycles]")
            };
            tool_ok(finish_tool_output_sanitized(&out_str, Some(footer)))
        }
        Err(e) => {
            let cycles = trace.machine.cycles();
            error!(cycles, error = %e, "VM error");
            drop(trace);

            let truncated = trunc_rx.try_recv().is_ok();
            let out_str = String::from_utf8_lossy(&drain_vm_output(&output_rx)).to_string();
            let msg = if out_str.is_empty() {
                format!("VM error after {cycles} cycles: {e}")
            } else {
                format!("VM error after {cycles} cycles: {e}\noutput so far:\n{out_str}")
            };
            // Bound the error message too: `e` can be verbose and the
            // "output so far" tail is capped only by the write cap, so a
            // long message must not exceed the shared budget. When the tail
            // was itself cut at the write cap, the marker rides in the
            // finish footer (finish_tool_output reserves room for it inside
            // the budget) so the truncation stays visible. Sanitizing before
            // the cap (via `finish_tool_output_sanitized`) keeps the footer
            // alive through the transcript re-cap even for Cf-heavy guest
            // output (see the ok-path comment).
            let marker = truncated.then(|| TRUNCATION_MARKER.to_string());
            tool_err(finish_tool_output_sanitized(&msg, marker))
        }
    }
}

/// Drain all buffered VM output after the machine sender has been dropped.
/// Uses a blocking `recv()` loop that terminates deterministically once the
/// sender end is gone (the channel is disconnected).
fn drain_vm_output(rx: &crossbeam_channel::Receiver<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Ok(chunk) = rx.recv() {
        out.extend_from_slice(&chunk);
    }
    out
}

/// The `run_riscv` tool: compiles Rust to a RISC-V ELF (or accepts a
/// pre-compiled one) and runs it in a `ckb-vm` sandbox, dispatching guest tool
/// calls back into the live [`ToolRegistry`].
///
/// A manual [`Tool`] impl rather than a `define_tool!` so the guest syscall
/// handler can be handed the caller's `x_credentials` and `working_dir`: the
/// guest's tool calls must run with the same context as the host agent's, and
/// neither macro form forwards `x_credentials`.
pub(crate) struct RunRiscV {
    registry: Weak<ToolRegistry>,
}

impl RunRiscV {
    pub fn new(registry: Weak<ToolRegistry>) -> Self {
        RunRiscV { registry }
    }
}

impl Tool for RunRiscV {
    type Args = RunRiscVInput;
    type Return = String;
    type Error = ToolExecError;

    fn name(&self) -> &'static str {
        "run_riscv"
    }

    fn group(&self) -> &'static str {
        "vm"
    }

    fn description(&self) -> &'static str {
        "Compile and run Rust code in a RISC-V sandboxed VM. PREFER the 'source' parameter over 'program'. With 'source', only provide a `fn main()` body — the tool auto-generates #![no_std], #![no_main], #[panic_handler], _start, and the `choreo` module. For externally-compiled ELFs, use 'program' (base64) or 'program_path' (path to an ELF file on disk) — the binary must be compiled with the choreographr syscall ABI. Use per-tool convenience wrappers: choreo::read_file(path), choreo::write_file(path, content, overwrite), choreo::db_get(key), choreo::db_set(key, value), choreo::db_delete(key), choreo::sh(command, workdir, timeout_ms), choreo::exec(command, args, workdir, timeout_ms), choreo::grep(pattern, regex, include, path, max_results), choreo::find(pattern, glob, path, max_results), choreo::http_request(method, url, headers, body, timeout_secs). CRITICAL: For grep, pass regex:true for regex patterns and regex:false for literal substring matching. The wrappers handle postcard encoding automatically. Use choreo::write(b\"...\") for VM output and choreo::exit(code) to finish. Do NOT use raw ecall with Linux syscall number 64 (write) — it is not supported. The guest is a single-hart RISC-V VM with the A (atomic) extension disabled, so guests must not use `core::sync::atomic` read-modify-write operations (they fail at compile time)."
    }

    fn supports_streaming_output() -> bool {
        true
    }

    fn budget(&self, _args_json: &str) -> Option<Duration> {
        // The call's budget covers the whole compile sequence (`rustfmt`, the
        // toolchain probe, then the build), and each step is armed with what the
        // previous ones left of it. The model has no argument that can move it.
        Some(VM_COMPILE_BUDGET)
    }

    fn describe_invocation(&self, args: &Self::Args) -> String {
        match (&args.source, &args.program, &args.program_path) {
            (Some(source), None, None) => {
                // The invocation description is built before the call is
                // dispatched, so it has no budget or cancel signal behind it;
                // formatting for display is bounded by the formatter's own
                // ceiling.
                let display = format_rust_source(source, RunControl::direct(VM_COMPILE_BUDGET));
                let mut parts = vec![format!(
                    "Compiling and running Rust code:\n```rust\n{display}\n```"
                )];
                if let Some(ref prog_args) = args.args
                    && !prog_args.is_empty()
                {
                    parts.push(format!("\nProgram args: {prog_args:?}."));
                }
                parts.push(String::from("\nAllocator: included."));
                parts.push(format!(
                    "\nMax cycles: {}.",
                    args.max_cycles.unwrap_or(DEFAULT_MAX_CYCLES)
                ));
                parts.push(format!(
                    "\nMemory: {} bytes.",
                    args.memory_size.unwrap_or(DEFAULT_VM_MEMORY)
                ));
                parts.concat()
            }
            (None, Some(_), None) => {
                "Running a pre-compiled RISC-V ELF binary (base64).".to_string()
            }
            (None, None, Some(path)) => {
                format!("Running a pre-compiled RISC-V ELF from file: {path}.")
            }
            _ => "Provide only one of 'source', 'program', or 'program_path'.".to_string(),
        }
    }

    fn return_string(ret: &Self::Return) -> String {
        ret.clone()
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "Rust source code for `fn main()`. CRITICAL: Do NOT include #![no_std], #![no_main], #[panic_handler], _start, or the `choreo` module — these are auto-generated. Do NOT use raw ecall with Linux syscall number 64 (write) — it is not supported. Use the provided wrappers (they handle postcard encoding automatically — no need to call choreo::tool_call or choreo::call directly):\n- choreo::write(b\"...\"), choreo::exit(code)\n- choreo::read_file(path: &str) -> String (line-numbered: a `path:`/`lines:` header then `N | content` lines — strip the header and gutter for raw text)\n- choreo::write_file(path: &str, content: &str, overwrite: bool)\n- choreo::db_get(key: &str) -> Vec<u8>, choreo::db_set(key: &str, value: &[u8]), choreo::db_delete(key: &str) -> bool\n- choreo::sh(command: &str, workdir: Option<&str>, timeout_ms: Option<u64>) -> String\n- choreo::exec(command: &str, args: &[&str], workdir: Option<&str>, timeout_ms: Option<u64>) -> String\n- choreo::grep(pattern: &str, regex: bool, include: Option<&str>, path: Option<&str>, max_results: Option<u32>) -> String — pass regex: true for regular expression patterns, regex: false for literal substring matching. include is a file glob filter (e.g. Some(\"*.rs\")). path scopes the search directory.\n- choreo::find(pattern: &str, glob: bool, path: Option<&str>, max_results: Option<u32>) -> String — glob: true = glob mode; false = auto-detect.\n- choreo::http_request(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>, timeout_secs: Option<u64>) -> String\nExample: `fn main() { let content = choreo::read_file(\"Cargo.toml\"); choreo::write(content.as_bytes()); }`. Alloc types are pre-imported: Vec, String, Box, format!, .to_string(). The guest is a single-hart RISC-V VM with the A (atomic) extension disabled — do not use `core::sync::atomic` read-modify-write operations (they fail at compile time)."
                },
                "program": {
                    "type": "string",
                    "description": "Base64-encoded RISC-V ELF binary. Only use if you compiled externally WITH the choreographr syscall ABI (syscall 0=postcard-encoded tool dispatch, 1=write, 93=exit). Programs using Linux syscall number 64 (write) will fail. When in doubt, use 'source' instead."
                },
                "program_path": {
                    "type": "string",
                    "description": &format!("Path to a pre-compiled RISC-V ELF binary on disk (absolute path recommended). Alternative to 'program' for workflows that compile externally with rustc, avoiding base64 encoding. Same ABI requirements as 'program' (choreographr syscall ABI: 0=postcard tool dispatch, 1=write, 93=exit). Max file size {} bytes ({}MB — ckb-vm's RISCV_MAX_MEMORY).", ckb_vm::RISCV_MAX_MEMORY, ckb_vm::RISCV_MAX_MEMORY / (1024 * 1024))
                },
                "args": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Command-line arguments passed to the guest program. Read them with choreo::args() -> Vec<Vec<u8>> in the guest code."
                },

                "max_cycles": {
                    "type": "integer",
                    "description": &format!("Maximum CPU cycles before VM termination (default: {DEFAULT_MAX_CYCLES})")
                },
                "memory_size": {
                    "type": "integer",
                    "description": &format!("VM memory size in bytes (default: {}, must be a multiple of 4096, max {} bytes = {}MB — ckb-vm's RISCV_MAX_MEMORY)", DEFAULT_VM_MEMORY, ckb_vm::RISCV_MAX_MEMORY, ckb_vm::RISCV_MAX_MEMORY / (1024 * 1024))
                }
            }
        })
    }

    fn execute(
        &self,
        args: Self::Args,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| ToolExecError("ToolRegistry no longer available".to_string()))?;
        let output = run_riscv_impl(&args, x_credentials, working_dir, None, registry, ctx);
        if output.is_error {
            Err(ToolExecError(output.content))
        } else {
            Ok(output.content)
        }
    }

    fn execute_streaming(
        &self,
        args: Self::Args,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        output_tx: crossbeam_channel::Sender<Vec<u8>>,
        ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| ToolExecError("ToolRegistry no longer available".to_string()))?;
        let output = run_riscv_impl(
            &args,
            x_credentials,
            working_dir,
            Some(output_tx),
            registry,
            ctx,
        );
        if output.is_error {
            Err(ToolExecError(output.content))
        } else {
            Ok(output.content)
        }
    }
}

/// Execute a RISC-V sandboxed program and return its output.
///
/// # Errors
///
/// Returns Err if the program cannot be assembled/executed or the sandbox
/// reports an error (the sandbox output becomes the error message).
pub fn execute_run_riscv_tool(
    input: &RunRiscVInput,
    working_dir: Option<&Path>,
) -> Result<String, ToolExecError> {
    let registry = Arc::new(ToolRegistry::new());
    let output = run_riscv_impl(input, None, working_dir, None, registry, None);
    if output.is_error {
        Err(ToolExecError(output.content))
    } else {
        Ok(output.content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_riscv_declares_the_guest_compile_budget() {
        // The tool builds a guest with a real `rustc` invocation, so the budget it
        // dispatches with IS that child's deadline. Naming the tool's own constant
        // here is what keeps the outer wait and the compiler from disagreeing.
        let tool = RunRiscV::new(std::sync::Weak::new());
        assert_eq!(
            Tool::budget(&tool, "{}"),
            Some(VM_COMPILE_BUDGET),
            "run_riscv must run under the guest-compile budget",
        );
        // A stray `timeout` argument cannot move it: only the shell group's schema
        // carries one.
        assert_eq!(
            Tool::budget(&tool, r#"{"timeout": 1000}"#),
            Some(VM_COMPILE_BUDGET),
        );
    }

    fn dummy_registry() -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::new())
    }

    #[test]
    fn run_riscv_requires_source_or_program() {
        let result = run_riscv_impl(
            &RunRiscVInput::default(),
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            result.content.contains("source") || result.content.contains("program"),
            "should mention source/program: {}",
            result.content
        );
    }

    #[test]
    fn run_riscv_rejects_both_source_and_program() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                source: Some("fn main() {}".to_string()),
                program: Some("AAAA".to_string()),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(result.content.contains("only one of"), "{}", result.content);
    }

    #[test]
    fn run_riscv_rejects_source_and_program_path() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                source: Some("fn main() {}".to_string()),
                program_path: Some("/tmp/some.elf".to_string()),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(result.content.contains("only one of"), "{}", result.content);
    }

    #[test]
    fn run_riscv_rejects_program_and_program_path() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                program: Some("AAAA".to_string()),
                program_path: Some("/tmp/some.elf".to_string()),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(result.content.contains("only one of"), "{}", result.content);
    }

    #[test]
    fn run_riscv_rejects_missing_program_file() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                program_path: Some("/nonexistent/definitely-not-here-choreo-9f3c2.elf".to_string()),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            result.content.contains("cannot read program file"),
            "{}",
            result.content
        );
    }

    #[test]
    fn run_riscv_rejects_invalid_base64() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                program: Some("!!!not-base64!!!".to_string()),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            result.content.contains("base64 decode error"),
            "{}",
            result.content
        );
    }

    #[test]
    fn run_riscv_rejects_non_aligned_memory() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                program: Some("AAAA".to_string()),
                memory_size: Some(100),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            result.content.contains("multiple of 4096"),
            "{}",
            result.content
        );
    }

    #[test]
    fn run_riscv_rejects_memory_too_small() {
        let result = run_riscv_impl(
            &RunRiscVInput {
                program: Some("AAAA".to_string()),
                memory_size: Some(4096),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            result.content.contains("at least 512KB"),
            "{}",
            result.content
        );
    }

    #[test]
    fn run_riscv_rejects_memory_over_4mb() {
        // One page over ckb-vm's hard cap (RISCV_MAX_MEMORY = 4MB in 0.24.14).
        // This must fail cleanly in OUR validation — FlatMemory::new_with_memory
        // would otherwise panic on the same input, taking down the tool thread.
        let result = run_riscv_impl(
            &RunRiscVInput {
                program: Some("AAAA".to_string()),
                memory_size: Some(ckb_vm::RISCV_MAX_MEMORY + 4096),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            result.content.contains("cannot exceed 4MB"),
            "{}",
            result.content
        );
    }

    #[test]
    fn vm_default_memory_tracks_ckb_vm_cap() {
        // The 4MB cap is not our choice: ckb-vm 0.24.14 hard-codes
        // RISCV_MAX_MEMORY = 4 << 20 and FlatMemory::new_with_memory asserts
        // on it. Pin the current upstream value so that if ckb-vm ever raises
        // the limit (upstream develop has removed the cap), this test fails
        // and the schema/description text can be updated in the same change.
        assert_eq!(ckb_vm::RISCV_MAX_MEMORY, 4 * 1024 * 1024);
        assert_eq!(DEFAULT_VM_MEMORY, ckb_vm::RISCV_MAX_MEMORY);
    }

    #[test]
    fn vm_default_max_cycles_is_pinned() {
        // Pin the default cycle budget so a deliberate change is a visible
        // one-line edit plus this test update, and the schema/description
        // drift test below cannot silently pass against an unintended value.
        assert_eq!(DEFAULT_MAX_CYCLES, 10_000_000);
    }

    #[test]
    fn vm_schema_and_invocation_document_default_max_cycles() {
        // The machine constructor, describe_invocation, and the JSON schema
        // must all agree on the default max_cycles — this is what the model
        // sees when deciding whether to pass max_cycles explicitly.
        let tool = RunRiscV::new(Weak::new());
        let schema = tool.schema();
        let desc = schema["properties"]["max_cycles"]["description"]
            .as_str()
            .unwrap_or_default();
        let expected = format!("default: {DEFAULT_MAX_CYCLES}");
        assert!(desc.contains(&expected), "schema max_cycles: {desc}");

        let inv = tool.describe_invocation(&RunRiscVInput {
            source: Some("fn main() {}".to_string()),
            ..Default::default()
        });
        let expected_inv = format!("Max cycles: {DEFAULT_MAX_CYCLES}.");
        assert!(inv.contains(&expected_inv), "invocation: {inv}");
    }

    #[test]
    fn run_riscv_accepts_valid_base64_program_with_4k_aligned_memory() {
        // "AAAA" decodes to 3 zero bytes — not a valid ELF, but that's caught at load time,
        // not during input validation. This test verifies that valid base64 + aligned memory
        // passes input validation (the error will be about ELF loading, not input).
        let result = run_riscv_impl(
            &RunRiscVInput {
                program: Some("AAAA".to_string()),
                memory_size: Some(512 * 1024),
                ..Default::default()
            },
            None,
            None,
            None,
            dummy_registry(),
            None,
        );
        // Should fail at ELF load, not at input validation
        assert!(result.is_error, "expected error: {}", result.content);
        assert!(
            !result.content.contains("base64 decode error"),
            "should not be base64 error: {}",
            result.content
        );
        assert!(
            !result.content.contains("multiple of 4096"),
            "should not be alignment error: {}",
            result.content
        );
        assert!(
            !result.content.contains("cannot exceed 4MB"),
            "should not be size error: {}",
            result.content
        );
        assert!(
            !result.content.contains("at least 512KB"),
            "should not be minimum size error: {}",
            result.content
        );
    }

    // -- Channel drain tests ----------------------------------------------
    //
    // These verify the blocking `recv()` drain pattern used in the
    // production path: drop the sender first (simulating `drop(trace)`
    // from run_riscv_impl), then recv() until Disconnected.

    #[test]
    fn channel_drain_empty_when_nothing_sent() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        drop(tx);

        let mut out = Vec::new();
        while let Ok(chunk) = rx.recv() {
            out.extend_from_slice(&chunk);
        }
        assert_eq!(out, [] as [u8; 0]);
    }

    #[test]
    fn channel_drain_single_chunk() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        tx.send(b"hello".to_vec()).unwrap();
        drop(tx);

        let mut out = Vec::new();
        while let Ok(chunk) = rx.recv() {
            out.extend_from_slice(&chunk);
        }
        assert_eq!(out, b"hello");
    }

    #[test]
    fn channel_drain_preserves_order() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        tx.send(b"hello ".to_vec()).unwrap();
        tx.send(b"world".to_vec()).unwrap();
        drop(tx);

        let mut out = Vec::new();
        while let Ok(chunk) = rx.recv() {
            out.extend_from_slice(&chunk);
        }
        assert_eq!(out, b"hello world");
    }

    #[test]
    fn channel_drain_multiple_chunks_closed_sender() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        tx.send(b"a".to_vec()).unwrap();
        tx.send(b"b".to_vec()).unwrap();
        tx.send(b"c".to_vec()).unwrap();
        drop(tx);

        let mut out = Vec::new();
        while let Ok(chunk) = rx.recv() {
            out.extend_from_slice(&chunk);
        }
        assert_eq!(out, b"abc");
    }

    // ── Heap bounds computation tests ──────────────────────────────────

    #[test]
    fn compute_heap_bounds_default_4mb() {
        let (base, size) = compute_heap_bounds(4 * 1024 * 1024);
        // Default 4 MB layout:
        //   stack_base = 0x300000 (3 MB)
        //   heap_base  = 0x040000 (256 KB)
        //   heap_end   = 0x300000 - 0x10000 = 0x2F0000
        //   heap_size  = 0x2F0000 - 0x040000 = 0x2B0000 (~2.75 MB)
        assert_eq!(base, 262_144);
        assert_eq!(size, 0x002B_0000);
    }

    #[test]
    fn compute_heap_bounds_16mb_layout() {
        // Documents how the heap scales for a 16MB VM — the size the tool
        // would offer once ckb-vm drops its 4MB RISCV_MAX_MEMORY cap:
        //   stack_base = 16MB - 16MB/4 = 12MB
        //   heap_end   = 12MB - 64KB = 12,517,376
        //   heap_size  = heap_end - 256KB = 12,255,232 (~11.7MB)
        let (base, size) = compute_heap_bounds(16 * 1024 * 1024);
        assert_eq!(base, 262_144);
        assert_eq!(
            size,
            16 * 1024 * 1024 - 4 * 1024 * 1024 - 64 * 1024 - 256 * 1024
        );
        assert_eq!(size, 12_255_232);
    }

    #[test]
    fn compute_heap_bounds_tiny_memory_no_underflow() {
        // memory_size of one page — heap_end would underflow without
        // saturating arithmetic.  Verify we get heap_size = 0.
        let (base, size) = compute_heap_bounds(4096);
        assert_eq!(base, 262_144);
        assert_eq!(size, 0);
    }

    #[test]
    fn compute_heap_bounds_exactly_enough_for_heap_base() {
        // memory_size where heap_end == heap_base → zero-size heap.
        // stack_base = 262144 - 262144/4 = 196608
        // heap_end = 196608 - 65536 = 131072
        // heap_size = 131072 - 262144 → saturates to 0
        let (base, size) = compute_heap_bounds(262_144);
        assert_eq!(base, 262_144);
        assert_eq!(size, 0);
    }
}
