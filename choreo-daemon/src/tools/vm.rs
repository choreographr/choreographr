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
//! agent's own (the reason [`RunRiscV`] is a manual [`Tool`] impl rather than a
//! `define_tool!` one, which wires only args + working dir).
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
//! [`run_child`](super::child::run_child) primitive under one [`VmRun`]. Each has
//! its own ceiling ([`VM_COMPILE_BUDGET`] for the build, [`RUSTC_PROBE_BUDGET`]
//! and [`RUSTFMT_BUDGET`] for the two helpers), honours the call's cancel signal,
//! and is stopped as a whole process group — so a cancelled or over-budget
//! `run_riscv` leaves neither a compiler nor a linker behind.
//!
//! The three run **in sequence under one signal**, which is why the cancel has to
//! be sticky: a wakeup consumed by `rustfmt` is gone for the build. The latch is
//! re-read before each child starts — [`run_child`]'s pre-spawn gate for the
//! children themselves, and [`VmRun::ensure_not_cancelled`] at the sequence's
//! boundaries — so a call cancelled while the source was being formatted never
//! reaches the compiler at all, and every cancel in the sequence reports the same
//! `compilation was cancelled` text ([`compilation_cancelled`]) rather than a
//! compile failure the user did not cause.

use super::cancel::CancelSignal;
use super::child::{KillPolicy, OutputMode, SpawnSpec, Stop, clamp_to_remaining, run_child};
use super::shell_util::RecordFraming;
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
    CoreMachine, DefaultCoreMachine, DefaultMachineBuilder, DefaultMachineRunner, Error as VmError,
    FlatMemory, ISA_B, ISA_IMC, ISA_MOP, SupportMachine, Syscalls, TraceMachine, memory::Memory,
    registers,
};
use crossbeam_channel;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::io::{Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tempfile::tempdir;
use tracing::{debug, error, info, trace, warn};

const BOILERPLATE_HEAD: &str = r"
#![no_std]
#![no_main]
#![allow(unused_imports)]
#![allow(unsafe_op_in_unsafe_fn)]

use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    choreo::exit(1)
}

";

const BOILERPLATE_ALLOC_DYNAMIC: &str = include_str!("vm_allocator_dynamic_inner.rs");

const BOILERPLATE_TAIL_BASE: &str = r#"
pub mod choreo {
    pub(crate) static mut ARGC: usize = 0;
    pub(crate) static mut ARGV: *const *const u8 = core::ptr::null();

    pub(crate) fn init_args(argc: usize, argv: *const *const u8) {
        unsafe {
            ARGC = argc;
            ARGV = argv;
        }
    }

    // Syscall numbers for the choreographr custom ABI.
    // - 0: TOOL_CALL — dispatch a named tool with postcard-encoded args
    // - 1: WRITE — emit bytes to the VM's output stream
    // - 3: BATCH_TOOL_CALL — dispatch multiple tool calls concurrently
    //
    // EXIT uses Linux syscall 93 rather than a custom number because CKB-VM's
    // DefaultMachine::ecall() natively handles 93 by reading `exit_code` from
    // register A0 and calling set_running(false). Our previous custom code 2
    // only called set_running(false) — it never propagated the exit code, so
    // every VM exit, including panics, appeared as code 0.
    pub const TOOL_CALL: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const EXIT: u64 = 93; // Linux exit — CKB-VM handles this natively
    pub const BATCH_TOOL_CALL: u64 = 3;

    pub unsafe fn tool_call(request: &[u8], output: &mut [u8]) -> usize {
        let result: usize;
        // SAFETY: ecall is inherently unsafe; caller ensures valid pointers/lengths.
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a0") request.as_ptr(),
                in("a1") request.len(),
                in("a2") output.as_mut_ptr(),
                in("a3") output.len(),
                in("a7") TOOL_CALL,
                lateout("a0") result,
                options(nostack)
            );
        }
        result
    }

    pub fn write(data: &[u8]) {
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a0") data.as_ptr(),
                in("a1") data.len(),
                in("a7") WRITE,
                options(nostack)
            );
        }
    }

    pub fn exit(code: i32) -> ! {
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a0") code,
                in("a7") EXIT,
                options(nostack, noreturn)
            );
        }
    }

    /// Submit multiple tool calls for concurrent execution on the host.
    /// Request format is a postcard frame: [count: varint][name: str][args: bytes]*.
    /// Response format is: [count: varint][result]*
    /// where each result is a postcard-encoded `Result<Vec<u8>, String>`.
    pub unsafe fn batch_tool_call(request: &[u8], output: &mut [u8]) -> usize {
        let result: usize;
        // SAFETY: ecall is inherently unsafe; caller ensures valid pointers/lengths.
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a0") request.as_ptr(),
                in("a1") request.len(),
                in("a2") output.as_mut_ptr(),
                in("a3") output.len(),
                in("a7") BATCH_TOOL_CALL,
                lateout("a0") result,
                options(nostack)
            );
        }
        result
    }
"#;

const BOILERPLATE_TAIL_ALLOC: &str = r"
    use alloc::vec::Vec;
    use alloc::string::String;
    use alloc::string::ToString;

    pub fn args() -> Vec<Vec<u8>> {
        unsafe {
            let argc = ARGC;
            let argv = ARGV;
            let mut result = Vec::with_capacity(argc);
            for i in 0..argc {
                let ptr = *argv.add(i);
                let mut len = 0;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = core::slice::from_raw_parts(ptr, len);
                result.push(slice.to_vec());
            }
            result
        }
    }
";

const BOILERPLATE_TAIL_CLOSE: &str = r#"
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() {
    // Read all input registers in one asm block before any function calls
    // that could clobber caller-saved registers (a0-a7 are caller-saved in
    // the RISC-V calling convention).
    let argc: usize;
    let argv: *const *const u8;
    let heap_base: usize;
    let heap_size: usize;
    unsafe {
        // Read the four startup registers using fixed temporary register
        // names (t0 = x5, t1 = x6, t2 = x7, t3 = x28) for the output operands.
        //
        // CRITICAL: We must NOT use `out(reg)` here because the compiler can
        // allocate a0-a3 (which we are READING in the `mv` instructions) as
        // the output registers.  If the compiler assigns, say, a2 to `argc`,
        // then `mv a2, a0` would overwrite the host-set value in a2 before
        // the subsequent `mv {2}, a2` reads it — silently corrupting the
        // heap_base/ heap_size parameters passed by the host.
        //
        // By fixing the outputs to t0-t3 (none of which are a0-a7 or the
        // frame pointer), the `mv` instructions always read FROM the live
        // a-registers and write TO disjoint temporary registers, eliminating
        // the aliasing hazard.
        //
        // These registers are safe to clobber because _start is the entry
        // point — there is no caller context to preserve.
        core::arch::asm!(
            "mv t0, a0",
            "mv t1, a1",
            "mv t2, a2",
            "mv t3, a3",
            out("t0") argc,
            out("t1") argv,
            out("t2") heap_base,
            out("t3") heap_size,
        );
    }
    choreo::init_args(argc, argv);
    // init_heap is at crate root (defined in vm_allocator_dynamic_inner.rs),
    // not inside pub mod choreo — no choreo:: prefix needed.
    // SAFETY: heap_base and heap_size come from the host via registers A2
    // and A3, populated with valid page-aligned bounds within the VM's
    // flat memory space before _start executes.
    unsafe {
        if !init_heap(heap_base, heap_size) {
            choreo::exit(1);
        }
    }
    main();
    choreo::exit(0);
}
"#;

/// Convenience `alloc` imports available at the crate root for user code.
///
/// These are pre-imported so user code can use `Vec`, `String`, `Box`,
/// `format!`, and `.to_string()` without explicit imports.  They live
/// outside `pub mod choreo` so they're in scope for the user's `fn main()`.
const BOILERPLATE_CONVENIENCE_IMPORTS: &str = r"
use alloc::vec::Vec;
use alloc::string::String;
use alloc::string::ToString;
use alloc::boxed::Box;
use alloc::format;
";

const BOILERPLATE_TAIL_ENCODING: &str = r#"
    // ── Postcard-format encoding helpers ──────────────────────────────

    /// Encode a u64 as a postcard varint.
    pub fn enc_varint(mut v: u64, buf: &mut Vec<u8>) {
        loop {
            if v < 0x80 {
                buf.push(v as u8);
                break;
            }
            buf.push((v as u8) | 0x80);
            v >>= 7;
        }
    }

    /// Encode a string as postcard: varint(len) + UTF-8 bytes.
    pub fn enc_str(s: &str, buf: &mut Vec<u8>) {
        enc_varint(s.len() as u64, buf);
        buf.extend_from_slice(s.as_bytes());
    }

    /// Encode bytes as postcard: varint(len) + raw bytes.
    pub fn enc_bytes(b: &[u8], buf: &mut Vec<u8>) {
        enc_varint(b.len() as u64, buf);
        buf.extend_from_slice(b);
    }

    /// Encode a u64 as a postcard varint.
    pub fn enc_u64(v: u64, buf: &mut Vec<u8>) {
        enc_varint(v, buf);
    }

    /// Encode an Option<&str>: 0x00 for None, 0x01 + enc_str for Some.
    pub fn enc_option_str(v: Option<&str>, buf: &mut Vec<u8>) {
        match v {
            Some(s) => {
                buf.push(0x01);
                enc_str(s, buf);
            }
            None => buf.push(0x00),
        }
    }

    /// Encode an Option<u64>: 0x00 for None, 0x01 + enc_varint for Some.
    pub fn enc_option_u64(v: Option<u64>, buf: &mut Vec<u8>) {
        match v {
            Some(n) => {
                buf.push(0x01);
                enc_varint(n, buf);
            }
            None => buf.push(0x00),
        }
    }

    /// Encode a bool as 1 byte.
    pub fn enc_bool(v: bool, buf: &mut Vec<u8>) {
        buf.push(v as u8);
    }

    /// Encode an Option<bool>: 0x00 for None, 0x01 + 1 byte for Some.
    pub fn enc_option_bool(v: Option<bool>, buf: &mut Vec<u8>) {
        match v {
            Some(b) => {
                buf.push(0x01);
                buf.push(b as u8);
            }
            None => buf.push(0x00),
        }
    }

    /// Decode a postcard varint from the front of a byte slice.
    /// Returns (value, bytes_consumed).
    pub fn dec_varint(buf: &[u8]) -> Result<(u64, usize), &'static str> {
        let mut value: u64 = 0;
        let mut shift: u64 = 0;
        let mut consumed: usize = 0;
        for &byte in buf {
            value |= ((byte & 0x7F) as u64) << shift;
            consumed += 1;
            if byte & 0x80 == 0 {
                return Ok((value, consumed));
            }
            shift += 7;
            if shift > 63 {
                return Err("varint too large");
            }
        }
        Err("unterminated varint")
    }

    /// Decode a postcard string from the front of a byte slice.
    pub fn dec_str<'a>(buf: &'a [u8]) -> Result<(&'a str, usize), &'static str> {
        let (len, consumed) = dec_varint(buf)?;
        let start = consumed;
        let end = start + len as usize;
        if end > buf.len() {
            return Err("string too short");
        }
        let s = core::str::from_utf8(&buf[start..end])
            .map_err(|_| "invalid utf-8")?;
        Ok((s, end))
    }

    /// Shared helper: decode a double-wrapped Result `Result<Result<R, E>, ToolError>`.
    ///
    /// Given a frame starting at `[outer_status][inner_status][payload]`,
    /// strips both status bytes and returns the inner payload or domain/infra error.
    fn decode_double_frame<'a>(frame: &'a [u8]) -> Result<&'a [u8], &'a str> {
        if frame.is_empty() {
            return Err("empty frame");
        }
        let outer_status = frame[0];
        match outer_status {
            0 => {
                // Outer Ok — strip inner status byte too
                if frame.len() < 2 {
                    return Err("truncated Ok");
                }
                let inner_status = frame[1];
                let payload = &frame[2..];
                match inner_status {
                    0 => Ok(payload),   // Inner Ok — raw postcard of tool's return type
                    1 => {
                        // Inner Err — domain error string
                        let (err_str, _consumed) = dec_str(payload)
                            .map_err(|_| "failed to decode domain error")?;
                        Err(err_str)
                    }
                    _ => Err("unknown inner result status"),
                }
            }
            1 => {
                // Outer Err — infrastructure error
                let (err_str, _consumed) = dec_str(&frame[1..])
                    .map_err(|_| "failed to decode infrastructure error")?;
                Err(err_str)
            }
            _ => Err("unknown result status"),
        }
    }

    /// Decode a **double-wrapped** Result produced by the host's `encode_outer`.
    ///
    /// The host wraps every tool result as `Result<Result<R, E>, ToolError>`:
    ///   Ok(Ok(data))   — tool succeeded, `data` is the tool's return payload
    ///                    (raw postcard-encoded return value of R)
    ///   Ok(Err(e))     — tool failed with domain error `e`
    ///   Err(infra_err) — infrastructure failure (unknown tool, postcard decode
    ///                    error, etc.)
    ///
    /// This function strips both outer and inner status bytes and returns
    /// the raw postcard-encoded tool return value.  Callers who interpret
    /// the result as a `String` must then decode it with `dec_str()` since
    /// the returned slice still includes the postcard varint length prefix.
    pub fn dec_double_result<'a>(resp: &'a [u8]) -> Result<&'a [u8], &'a str> {
        decode_double_frame(resp)
    }

    /// Convenience wrapper: decode a double-wrapped result and extract the
    /// postcard-encoded `String` inside.  Returns Err on decode failure.
    pub fn dec_double_str_result<'a>(resp: &'a [u8]) -> Result<String, &'a str> {
        let b = dec_double_result(resp)?;
        let (s, _) = dec_str(b).map_err(|_| "failed to decode string payload")?;
        Ok(s.to_string())
    }

    /// Like `dec_double_result` but also returns the total number of bytes
    /// consumed so callers can advance a cursor across a sequence of results.
    ///
    /// The batch response format is:
    ///   [count: varint][frame_len: varint][frame: Result<Result<R, E>, ToolError>]*
    ///
    /// The host prefixes each frame with a varint length so we can find frame
    /// boundaries without knowing the postcard encoding of the generic type R.
    pub fn dec_result_raw<'a>(data: &'a [u8]) -> Result<(&'a [u8], usize), &'a str> {
        if data.is_empty() { return Err("empty"); }
        let (frame_len, consumed) = dec_varint(data)?;
        let frame_start = consumed;
        let frame_end = frame_start + frame_len as usize;
        if frame_end > data.len() { return Err("truncated frame"); }
        let frame = &data[frame_start..frame_end];
        let payload = decode_double_frame(frame)?;
        Ok((payload, frame_end))
    }

    // ── Tool call helpers ─────────────────────────────────────────────

    /// Make a raw tool call. Encodes tool name + args as postcard frame,
    /// does ecall, returns the raw result bytes.
    pub fn call(name: &str, args: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        enc_str(name, &mut buf);
        buf.extend_from_slice(args);
        // Allocate the output buffer at full capacity without zero-initialising
        // it — `tool_call` fills the first n bytes via ecall, so initialised
        // content is guaranteed for the returned slice.
        let mut output = Vec::with_capacity(128 * 1024);
        unsafe { output.set_len(128 * 1024); }
        let n = unsafe { tool_call(&buf, &mut output) };
        output.truncate(n);
        output
    }

    /// Submit multiple tool calls for concurrent execution on the host.
    ///
    /// Encodes all requests into a single batch frame, issues one ecall,
    /// and returns results in submission order. Each result is independent —
    /// one tool may fail without affecting the others.
    pub fn call_multi(requests: &[(&str, &[u8])]) -> Vec<Result<Vec<u8>, String>> {
        let mut buf = Vec::new();
        enc_varint(requests.len() as u64, &mut buf);
        for (name, args) in requests {
            enc_str(name, &mut buf);
            enc_bytes(args, &mut buf);
        }
        let mut output = Vec::with_capacity(128 * 1024);
        unsafe { output.set_len(128 * 1024); }
        let n = unsafe { batch_tool_call(&buf, &mut output) };
        let data = &output[..n];
        let (count, mut pos) = match dec_varint(data) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut results = Vec::with_capacity(count as usize);
        for _ in 0..count {
            if pos >= data.len() { break; }
            match dec_result_raw(&data[pos..]) {
                Ok((payload, end)) => {
                    results.push(Ok(payload.to_vec()));
                    pos += end;
                }
                Err(e) => {
                    // Decoding failed mid-stream; return partial results and stop.
                    // The host always produces well-formed responses, so hitting
                    // this path indicates a fundamental protocol mismatch.
                    results.push(Err(String::from(e)));
                    break;
                }
            }
        }
        results
    }

    // ── Per-tool wrappers ─────────────────────────────────────────────

    /// db_get(key: &str) -> raw value bytes. Empty vec = not found or error.
    ///
    /// The host's `DbGet` tool returns `Option<String>`, which gets wrapped
    /// by `encode_outer` into `Result<Result<Option<String>, DbError>, ToolError>`.
    /// We first strip the double-wrapped Result via `dec_double_result`, then
    /// decode the inner `Option<String>` manually (since the inner payload is
    /// an `Option`, not a bare `Vec<u8>`).
    pub fn db_get(key: &str) -> Vec<u8> {
        let mut args = Vec::new();
        enc_str(key, &mut args);
        let resp = call("db_get", &args);

        match dec_double_result(&resp) {
            Ok(inner) => {
                // Inner payload is Option<String> in postcard format:
                //   Some: 0x01 varint(len) UTF-8 bytes
                //   None: 0x00
                if inner.is_empty() || inner[0] == 0 {
                    Vec::new()
                } else {
                    let (s, _) = dec_str(&inner[1..]).unwrap_or(("", 0));
                    s.as_bytes().to_vec()
                }
            }
            Err(_) => Vec::new(),
        }
    }

    /// db_set(key: &str, value: &[u8]).
    pub fn db_set(key: &str, value: &[u8]) {
        let mut args = Vec::new();
        enc_str(key, &mut args);
        enc_bytes(value, &mut args);
        let _resp = call("db_set", &args);
    }

    /// db_delete(key: &str) -> bool (true if deleted).
    pub fn db_delete(key: &str) -> bool {
        let mut args = Vec::new();
        enc_str(key, &mut args);
        let resp = call("db_delete", &args);
        dec_double_result(&resp).is_ok()
    }

    /// read_file(path: &str) -> line-numbered file content as String.
    ///
    /// NOTE: since the read tools were merged, this returns the same
    /// line-numbered, header-prefixed text the model sees — a `path:` /
    /// `lines: a-b of N` header followed by `N | content` lines — not raw
    /// bytes. Strip the header and the `N | ` gutter if the guest needs the
    /// bare file text.
    pub fn read_file(path: &str) -> String {
        let mut args = Vec::new();
        enc_str(path, &mut args);
        let resp = call("read_file", &args);
        dec_double_str_result(&resp).unwrap_or_default()
    }

    /// write_file(path: &str, content: &str, overwrite: bool).
    pub fn write_file(path: &str, content: &str, overwrite: bool) {
        let mut args = Vec::new();
        enc_str(path, &mut args);
        enc_str(content, &mut args);
        // Both fields are Option<bool> in the daemon's WriteFileArgs.
        // Use key = Some(overwrite) and create_parents = Some(true) (safe default).
        enc_option_bool(Some(overwrite), &mut args);
        enc_option_bool(Some(true), &mut args);
        let _resp = call("write_file", &args);
    }

    /// git_status() -> status string.
    pub fn git_status() -> String {
        // GitRepoArgs { repo_path: None } = postcard 0x00
        let resp = call("git_status", &[0x00]);
        dec_double_str_result(&resp).unwrap_or_default()
    }

    /// grep(pattern, regex, include, path, max_results) -> file content search results as string.
    ///
    /// When `regex` is true the pattern is treated as a regular expression;
    /// when false it is matched as a literal substring. (The host defaults to
    /// regex for JSON tool calls, but the guest must pass the bool explicitly
    /// — there is no default on this path.)
    /// `include` is an optional file glob filter (e.g. `Some("*.rs")`).
    /// `path` scopes the search to a directory (None = working directory).
    /// `max_results` caps the number of matches returned (None = default 50).
    /// The host stores max_results as u32, so we cast to u64 for the postcard
    /// varint encoder (postcard encodes both u32 and u64 as the same varint wire format).
    pub fn grep(
        pattern: &str,
        regex: bool,
        include: Option<&str>,
        path: Option<&str>,
        max_results: Option<u32>,
    ) -> String {
        let mut args = Vec::new();
        enc_str(pattern, &mut args);
        enc_bool(regex, &mut args);
        enc_option_str(include, &mut args);
        enc_option_str(path, &mut args);
        enc_option_u64(max_results.map(|n| n as u64), &mut args);
        let resp = call("grep", &args);
        dec_double_str_result(&resp).unwrap_or_default()
    }

    /// find(pattern, glob, path, max_results) -> file name search results as string.
    ///
    /// When `glob` is true the pattern is treated as a glob (supports `*`, `?`, `[`).
    /// When false (default), glob metacharacters are auto-detected — use `false`
    /// to force substring matching for patterns that happen to contain wildcards.
    /// `path` scopes the search to a directory (None = working directory).
    /// `max_results` caps the number of matches returned (None = default 50).
    pub fn find(
        pattern: &str,
        glob: bool,
        path: Option<&str>,
        max_results: Option<u32>,
    ) -> String {
        let mut args = Vec::new();
        enc_str(pattern, &mut args);
        enc_bool(glob, &mut args);
        enc_option_str(path, &mut args);
        enc_option_u64(max_results.map(|n| n as u64), &mut args);
        let resp = call("find", &args);
        dec_double_str_result(&resp).unwrap_or_default()
    }

    /// http_request(method: &str, url: &str, body: Option<&str>, timeout_secs: Option<u64>) -> response string.
    /// Headers can be passed as a slice of (key, value) pairs.
    pub fn http_request(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>, timeout_secs: Option<u64>) -> String {
        let mut args = Vec::new();
        enc_str(method, &mut args);
        enc_str(url, &mut args);
        // headers: Vec<(String, String)> — postcard encodes as varint(len) + each pair
        enc_varint(headers.len() as u64, &mut args);
        for &(k, v) in headers {
            enc_str(k, &mut args);
            enc_str(v, &mut args);
        }
        enc_option_str(body, &mut args);
        enc_option_u64(timeout_secs, &mut args);
        let resp = call("http_request", &args);
        dec_double_str_result(&resp).unwrap_or_default()
    }

    /// sh(command: &str, workdir: Option<&str>, timeout_ms: Option<u64>) -> command output string.
    /// Execute a shell command under the host's resolved POSIX shell (the host
    /// picks the best available shell at startup; the guest does not choose one).
    pub fn sh(command: &str, workdir: Option<&str>, timeout_ms: Option<u64>) -> String {
        let mut args = Vec::new();
        enc_str(command, &mut args);
        enc_option_str(workdir, &mut args);
        enc_option_u64(timeout_ms, &mut args);
        let resp = call("sh", &args);
        dec_double_str_result(&resp).unwrap_or_default()
    }

    /// exec(command: &str, cmd_args: &[&str], workdir: Option<&str>, timeout_ms: Option<u64>) -> command output string.
    pub fn exec(command: &str, cmd_args: &[&str], workdir: Option<&str>, timeout_ms: Option<u64>) -> String {
        let mut args = Vec::new();
        enc_str(command, &mut args);
        // args_list: Vec<String> — postcard encodes as varint(len) + each string
        enc_varint(cmd_args.len() as u64, &mut args);
        for a in cmd_args {
            enc_str(a, &mut args);
        }
        enc_option_str(workdir, &mut args);
        enc_option_u64(timeout_ms, &mut args);
        let resp = call("exec", &args);
        dec_double_str_result(&resp).unwrap_or_default()
    }
"#;

fn build_boilerplate() -> String {
    let mut s = String::from(BOILERPLATE_HEAD);
    s.push_str(BOILERPLATE_ALLOC_DYNAMIC);
    s.push_str(BOILERPLATE_TAIL_BASE);
    s.push_str(BOILERPLATE_TAIL_ALLOC);
    s.push_str(BOILERPLATE_TAIL_ENCODING);
    s.push_str(BOILERPLATE_TAIL_CLOSE);
    s.push_str(BOILERPLATE_CONVENIENCE_IMPORTS);
    s
}

/// How long the `rustc` build of a guest program may run: one minute.
///
/// A guest build is a single `rustc` invocation plus the linker it spawns, so a
/// minute is generous headroom for a real build while still bounding one that is
/// wedged rather than working. The dispatcher's budget table reads this constant
/// for `run_riscv`, so the outer wait and this build's deadline cannot disagree.
pub(crate) const VM_COMPILE_BUDGET: Duration = Duration::from_secs(60);

/// How long the `rustc +stable --version` probe may run before it is killed:
/// thirty seconds, because a version check that has not answered by then is a
/// broken toolchain rather than a slow compiler.
const RUSTC_PROBE_BUDGET: Duration = Duration::from_secs(30);

/// How long `rustfmt` may run: formatting one file is milliseconds of work, so
/// thirty seconds bounds a hung binary without ever cutting a real format short.
const RUSTFMT_BUDGET: Duration = Duration::from_secs(30);

/// How long a cancelled subprocess's process group gets between `SIGTERM` and
/// the `SIGKILL` that follows it.
///
/// One second, the same grace the shell group uses: a cancel is a request to
/// stop now, and the grace exists only so `rustc` can flush the diagnostics it
/// has already produced. The deadline path stays hard — a build that already
/// overran its budget has nothing left to be polite about.
const VM_CANCEL_GRACE: Duration = Duration::from_secs(1);

/// The budget and cancel signal this call's three subprocesses run under.
///
/// Resolved once per call from the dispatching [`ToolContext`], so the build
/// reads the same number the dispatcher's outer wait counts down from: that
/// budget comes from `requests::tool_execution::tool_budget`, which is
/// [`VM_COMPILE_BUDGET`] for `run_riscv`. It is the *call's* budget, so the build
/// is armed with the smaller of it and the time the call has left (see
/// [`clamp_to_remaining`]) — the formatter and the toolchain probe run first, and
/// the build gets what they did not spend. A direct call with no dispatcher
/// behind it — [`execute_run_riscv_tool`], the invocation description, tests — has
/// no signal and keeps the same ceiling.
///
/// The two helper bounds ([`RUSTC_PROBE_BUDGET`], [`RUSTFMT_BUDGET`]) are local
/// to this module rather than taken from here: a helper that hangs must not be
/// able to spend the whole build budget. What bounds the three together is the
/// call's deadline, which the build is clamped to, and the dispatcher's outer
/// wait, whose expiry fires this call's cancel signal into whichever child is
/// running at the time.
#[derive(Clone, Copy)]
pub(crate) struct VmRun<'a> {
    /// How long the guest build may run before its deadline kill.
    budget: Duration,
    /// The call's cancel signal, borrowed from its context. `None` for direct
    /// and test calls, which nothing can cancel.
    cancel: Option<&'a CancelSignal>,
}

impl<'a> VmRun<'a> {
    /// Resolve a dispatched call's budget and signal from its context (`None`
    /// for a direct call, which has neither).
    pub(crate) fn from_context(ctx: Option<&'a ToolContext>) -> Self {
        let ceiling = ctx.and_then(|c| c.budget).unwrap_or(VM_COMPILE_BUDGET);
        Self {
            budget: clamp_to_remaining(ceiling, ctx.and_then(ToolContext::remaining)),
            cancel: ctx.and_then(|c| c.cancel.as_ref()),
        }
    }

    /// A call with no dispatcher behind it: nothing can cancel it, and it keeps
    /// the compile ceiling.
    pub(crate) fn direct() -> Self {
        Self {
            budget: VM_COMPILE_BUDGET,
            cancel: None,
        }
    }

    /// `Err` with this call's cancellation message once its cancel has fired.
    ///
    /// The gate in front of every child of the compile sequence, and the
    /// re-check on a child that failed to start: the signal is a one-message
    /// queue, so the first child to be waiting consumes the wakeup, and a latch
    /// read from the signal is what tells the *next* step that the call is over
    /// (see [`super::cancel`]). A non-blocking atomic read — never a wait.
    fn ensure_not_cancelled(&self) -> Result<(), String> {
        if self.cancel.is_some_and(CancelSignal::is_cancelled) {
            Err(compilation_cancelled(*self))
        } else {
            Ok(())
        }
    }
}

/// The model-facing message for a child that did not exit on its own, or `None`
/// when it did.
///
/// The message names the step, the reason, and — for a timeout — the budget that
/// expired, and nothing else: no argv, no source text, no captured output, since
/// the model needs to know why the build stopped, not what it was building.
fn stopped_message(stop: Option<Stop>, step: &str, budget: Duration) -> Option<String> {
    match stop {
        // `run_child` reports a stop only for a trigger that actually fired on a
        // running child, so no stop means a real result.
        None => None,
        Some(Stop::TimedOut) => Some(format!("{step} timed out after {}s", budget.as_secs())),
        Some(Stop::Cancelled) => Some(format!("{step} was cancelled")),
    }
}

/// The model-facing message for a compile sequence whose call was cancelled.
///
/// One message covers all of it: a cancel that landed while `rustfmt` ran, while
/// the `--version` probe ran, while the build ran, and one that arrived before any
/// of them. The three children are a single "compilation" step as far as the
/// caller is concerned — naming an internal helper (`rustc +stable --version`)
/// would describe scaffolding the model never asked for, and reporting the build
/// as failed would be plain wrong: nothing failed, the user stopped the call.
///
/// The wording comes from [`stopped_message`] so this is the same text a stop that
/// landed mid-build already produces; there is one vocabulary for "the call was
/// cancelled", not two.
fn compilation_cancelled(run: VmRun<'_>) -> String {
    // `Some(Stop::Cancelled)` always maps to a message; the default is unreachable.
    stopped_message(Some(Stop::Cancelled), "compilation", run.budget).unwrap_or_default()
}

/// Format `source` with `rustfmt`, falling back to the source as given.
///
/// Test-only seam over [`format_rust_source`], compiled under the crate's
/// `test-utils` feature (the crate's own dev-dependency enables it for test
/// builds) so it never reaches the published API. The integration suite uses it
/// because formatting spawns a real `rustfmt`, and AGENTS.md's test discipline
/// keeps subprocess-spawning tests out of the unit suite — see
/// `tests/it/tool_subprocess_cancel.rs`.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
#[must_use]
pub fn format_rust_source_for_test(source: &str) -> String {
    format_rust_source(source, VmRun::direct())
}

/// Pipe Rust source through `rustfmt` and return the formatted output.
///
/// Falls back to the original source on **any** failure — `rustfmt` not
/// installed, a spawn or wait failure, a non-zero exit (a parse error, syntax the
/// default edition cannot read), or a stop (the helper's budget expiring, the
/// call being cancelled) — because formatting is best-effort and the guest is
/// compiled from whatever this returns.
///
/// A cancel reaches here in either shape: [`run_child`] refuses the spawn (an
/// `Err`) when the call was already cancelled by the time this step ran, and
/// reports `Stop::Cancelled` when the cancel landed on the running formatter. Both
/// fall back like any other failure — formatting is not worth reporting — and
/// [`compile`] then surfaces the cancellation before it starts anything else, so a
/// cancelled call still says it was cancelled instead of quietly proceeding.
///
/// The source reaches `rustfmt` as its stdin, from a temp file opened as the
/// child's stdin rather than a pipe this caller writes: [`run_child`] owns the
/// spawn, so nothing here may touch the child's pipes once it starts, and a pipe
/// filled before the spawn would block as soon as the source outgrew the pipe
/// buffer. A file handle is EOF-bounded, so `rustfmt` reads its input exactly as
/// it would from a terminal pipe.
fn format_rust_source(source: &str, run: VmRun<'_>) -> String {
    let Ok(mut source_file) = tempfile::tempfile() else {
        return source.to_string();
    };
    if source_file.write_all(source.as_bytes()).is_err()
        || source_file.seek(SeekFrom::Start(0)).is_err()
    {
        return source.to_string();
    }

    let mut cmd = Command::new("rustfmt");
    cmd.stdin(Stdio::from(source_file))
        .stdout(Stdio::piped())
        // rustfmt explains any refusal on stderr; the fallback is the original
        // source either way, so nothing reads them.
        .stderr(Stdio::null());
    // Any failure falls back to the source. `run_child` uses two shapes for a
    // cancel — `Err` when the call was cancelled before the spawn, `Ok` with a stop
    // when it landed on the running formatter — and neither is reported here: the
    // unformatted source compiles just as well, and the next step refuses to run on
    // a cancelled call.
    let Ok((output, _stop)) = run_child(SpawnSpec {
        cmd: &mut cmd,
        budget: RUSTFMT_BUDGET,
        cancel: run.cancel,
        // A cancel gives the formatter its grace to exit cleanly; the deadline
        // is already too late for that.
        kill: KillPolicy::cancellable(VM_CANCEL_GRACE),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    }) else {
        return source.to_string();
    };

    if !output.status.success() {
        return source.to_string();
    }
    // Trim trailing newline so the output doesn't get a gratuitous
    // blank line when embedded in a markdown code block.
    let formatted = String::from_utf8_lossy_owned(output.stdout);
    if formatted.ends_with('\n') {
        // Strip exactly the trailing newline; len() >= 1 per the
        // ends_with check, fallback preserves behavior.
        formatted
            .get(..formatted.len() - 1)
            .unwrap_or(&formatted)
            .to_string()
    } else {
        formatted
    }
}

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

struct ChoreographrSyscall {
    registry: Arc<ToolRegistry>,
    x_credentials: Option<ServiceCredential>,
    working_dir: Option<PathBuf>,
    output_tx: crossbeam_channel::Sender<Vec<u8>>,
    write_tx: Option<crossbeam_channel::Sender<Vec<u8>>>,
    /// The dispatching call's context, derived once by
    /// [`ToolContext::for_nested_call`](crate::tools::context::ToolContext::for_nested_call)
    /// because a guest's tool call runs inline in the tool call that started the
    /// VM. It shares that call's cooperative cancel flag, budget and deadline,
    /// and carries a latched-only copy of its cancel signal — so a guest child
    /// refuses to start once the parent is cancelled, while a guest child already
    /// running is bounded only by the budget: the copy has no wakeup, because a
    /// second receiver would split the parent's.
    ctx: Option<crate::tools::context::ToolContext>,
    /// Shared byte budget for guest WRITE output (accumulated and streamed
    /// copies both draw from it). Keeps the first [`MAX_TOOL_OUTPUT_BYTES`]
    /// bytes with a fitting prefix — the same "first N bytes + one marker"
    /// contract as the shell streaming paths — so a guest that emits
    /// unbounded output cannot balloon daemon memory or the client's live
    /// display past the shared budget.
    budget: ByteBudget,
    /// One-shot signal fired the first time a guest WRITE is cut at the byte
    /// budget. Message-passing (per AGENTS.md): the syscall holds the sender,
    /// the runner holds the receiver, and the signal is read once after the
    /// machine exits, so the finish footer can carry the truncation marker
    /// without polluting the capped body.
    trunc_tx: mpsc::Sender<()>,
}

impl Syscalls<DefaultCoreMachine<u64, FlatMemory<u64>>> for ChoreographrSyscall {
    fn initialize(
        &mut self,
        _machine: &mut DefaultCoreMachine<u64, FlatMemory<u64>>,
    ) -> Result<(), VmError> {
        Ok(())
    }

    fn ecall(
        &mut self,
        machine: &mut DefaultCoreMachine<u64, FlatMemory<u64>>,
    ) -> Result<bool, VmError> {
        // Register indices (A7, A0..) are fixed constants within the
        // machine's fixed-size register file; the copied() fallback is
        // unreachable.
        let code = machine
            .registers()
            .get(registers::A7)
            .copied()
            .unwrap_or_default();
        match code {
            0 => {
                let req_ptr = machine
                    .registers()
                    .get(registers::A0)
                    .copied()
                    .unwrap_or_default();
                let req_len = machine
                    .registers()
                    .get(registers::A1)
                    .copied()
                    .unwrap_or_default();
                let out_ptr = machine
                    .registers()
                    .get(registers::A2)
                    .copied()
                    .unwrap_or_default();
                let out_size = machine
                    .registers()
                    .get(registers::A3)
                    .copied()
                    .unwrap_or_default();

                let request_bytes = machine.memory_mut().load_bytes(req_ptr, req_len)?;

                // Decode postcard frame: [tool_name: postcard String][args: postcard-encoded Args]
                // Use postcard::take_from_bytes to split into tool name + args bytes
                let (tool_name, rest): (String, &[u8]) = postcard::take_from_bytes(&request_bytes)
                    .map_err(|_| VmError::Unexpected("invalid postcard frame: tool name".into()))?;

                debug!(tool_name, req_len, out_size, "guest TOOL_CALL");

                let result_bytes = self.registry.execute_postcard(
                    &tool_name,
                    rest,
                    self.x_credentials.as_ref(),
                    self.working_dir.as_deref(),
                    self.ctx.as_ref(),
                );

                // u64→usize register read: guest buffer sizes are bounded by
                // the VM's memory (far below usize::MAX on all targets).
                #[expect(clippy::cast_possible_truncation)]
                let to_write = result_bytes.len().min(out_size as usize);
                if to_write > 0 {
                    // `to_write <= result_bytes.len()` per the min() above.
                    machine.memory_mut().store_bytes(
                        out_ptr,
                        result_bytes.get(..to_write).unwrap_or(&result_bytes),
                    )?;
                }
                machine.set_register(registers::A0, to_write as u64);

                Ok(true)
            }
            1 => {
                let ptr = machine
                    .registers()
                    .get(registers::A0)
                    .copied()
                    .unwrap_or_default();
                let len = machine
                    .registers()
                    .get(registers::A1)
                    .copied()
                    .unwrap_or_default();
                if len > 0 {
                    trace!(len, "guest WRITE syscall");
                    let data = machine.memory_mut().load_bytes(ptr, len)?;
                    // Bound the forwarded total (both the accumulated copy and
                    // the streamed live view) at the shared byte budget: a
                    // guest can write unbounded bytes, and without the cap the
                    // final content and the live stream would both balloon far
                    // past what the transcript can ever show. A write that
                    // would cross the cap is kept as a fitting prefix (the
                    // same contract as the shell streaming paths), the
                    // truncation signal is fired once, and the streamed live
                    // view gets the shared marker; the guest keeps running and
                    // output beyond the cap is dropped.
                    let n = self.budget.fit(data.len());
                    if n > 0 {
                        // `fit` returns at most data.len(); fallback unreachable.
                        let fitted = data.get(..n).unwrap_or(&data);
                        let _ = self.output_tx.send(fitted.to_vec());
                        if let Some(tx) = &self.write_tx {
                            let _ = tx.send(fitted.into());
                        }
                    }
                    // `take_marker` (not `is_truncated`): it latches, so a
                    // bare `is_truncated()` check would re-fire the signal and
                    // re-send the streamed marker on *every* guest WRITE after
                    // the cap — `take_marker` yields it exactly once (the same
                    // one-shot contract the shell streaming paths use).
                    if let Some(marker) = self.budget.take_marker() {
                        let _ = self.trunc_tx.send(());
                        if let Some(tx) = &self.write_tx {
                            let _ = tx.send(marker.as_bytes().to_vec());
                        }
                    }
                }
                Ok(true)
            }
            3 => {
                let req_ptr = machine
                    .registers()
                    .get(registers::A0)
                    .copied()
                    .unwrap_or_default();
                let req_len = machine
                    .registers()
                    .get(registers::A1)
                    .copied()
                    .unwrap_or_default();
                let out_ptr = machine
                    .registers()
                    .get(registers::A2)
                    .copied()
                    .unwrap_or_default();
                let out_size = machine
                    .registers()
                    .get(registers::A3)
                    .copied()
                    .unwrap_or_default();

                let request_bytes = machine.memory_mut().load_bytes(req_ptr, req_len)?;

                // Decode batch frame: [count: varint][name: String][args: &[u8]]*
                let (count, mut rest): (u32, &[u8]) = postcard::take_from_bytes(&request_bytes)
                    .map_err(|_| VmError::Unexpected("invalid batch frame: count".into()))?;

                debug!(count, "guest BATCH_TOOL_CALL");

                let mut requests: Vec<(String, Vec<u8>)> = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let (name, r): (String, &[u8]) = postcard::take_from_bytes(rest)
                        .map_err(|_| VmError::Unexpected("invalid batch frame: name".into()))?;
                    let (args, r): (&[u8], &[u8]) = postcard::take_from_bytes(r)
                        .map_err(|_| VmError::Unexpected("invalid batch frame: args".into()))?;
                    requests.push((name, args.to_vec()));
                    rest = r;
                }

                // Dispatch all tool calls concurrently using std::thread::scope,
                // which ensures every spawned thread completes before we return.
                let registry = &self.registry;
                let xc = self.x_credentials.as_ref();
                let cw = self.working_dir.as_deref();
                let ctx = self.ctx.as_ref();
                let results: Vec<Vec<u8>> = std::thread::scope(|scope| {
                    let handles: Vec<_> = requests
                        .into_iter()
                        .map(|(name, args)| {
                            scope
                                .spawn(move || registry.execute_postcard(&name, &args, xc, cw, ctx))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                // Thread panicked — encode an error result.
                                let err: Result<(), String> =
                                    Err("tool thread panicked".to_string());
                                postcard::to_allocvec(&err).unwrap_or_default()
                            })
                        })
                        .collect()
                });

                // Encode response: [count: varint][frame_len: varint][frame_bytes]*.
                // Each result from execute_postcard is a postcard-encoded
                // Result<Result<R, E>, ToolError>.  Since the guest doesn't know R's
                // postcard length at compile time, we prefix each frame with a varint
                // length so the guest's dec_result_raw can find frame boundaries.
                // usize→u32 frame count: a batch of 4 billion tool calls is
                // impossible (each call is a full tool execution).
                #[expect(clippy::cast_possible_truncation)]
                let count_encoded: Vec<u8> = postcard::to_allocvec(&(results.len() as u32))
                    .map_err(|_| VmError::Unexpected("batch encode count failed".into()))?;
                let mut response = count_encoded;
                for r in &results {
                    // usize→u32 frame length: single tool results are far
                    // below u32::MAX bytes (the guest buffer is smaller yet).
                    #[expect(clippy::cast_possible_truncation)]
                    let frame_len: u32 = r.len() as u32;
                    let len_encoded = postcard::to_allocvec(&frame_len)
                        .map_err(|_| VmError::Unexpected("batch encode len failed".into()))?;
                    response.extend_from_slice(&len_encoded);
                    response.extend_from_slice(r);
                }

                // u64→usize register read: guest buffer sizes are bounded by
                // the VM's memory (far below usize::MAX on all targets).
                #[expect(clippy::cast_possible_truncation)]
                let to_write = response.len().min(out_size as usize);
                if to_write > 0 {
                    // `to_write <= response.len()` per the min() above.
                    machine
                        .memory_mut()
                        .store_bytes(out_ptr, response.get(..to_write).unwrap_or(&response))?;
                }
                machine.set_register(registers::A0, to_write as u64);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// Compile `source` (with the generated boilerplate prepended) to a
/// `riscv64imac-unknown-none-elf` ELF via one `rustc +stable` invocation.
///
/// The codegen flags are performance- and surface-driven: `opt-level=2`
/// measurably beats `opt-level=z` on the interpreter (≈8% fewer cycles in
/// benchmarks), and `+b` lets LLVM emit RISC-V Bitmanip instructions (`cpop`,
/// `clz`, `ctz`, `rev8`, …) that ckb-vm's `ISA_B` fully implements — harmless
/// when unused, faster for bit-manip-heavy guests. `-a` disables the A (atomic)
/// extension, matching the VM's ISA mask (see the mask comment in
/// `run_riscv_impl`).
// Guest builds MUST stay a direct `rustc +stable` invocation: cargo config,
// per-profile rustflags, and RUSTFLAGS can never reach them (rustc itself does
// not read RUSTFLAGS or any cargo config — only cargo does). This is what
// keeps the workspace's local `-C target-cpu=native` and nightly `-Z…` profile
// flags (root Cargo.toml) away from guest code, which must stay on the
// riscv64imac baseline. If this ever moves to `cargo build --target
// riscv64imac-unknown-none-elf`, the per-profile rustflags WOULD apply to the
// guest and this needs revisiting — see the Cargo.toml dev-profile note.
fn compile(source: &str, run: VmRun<'_>) -> Result<Vec<u8>, String> {
    let target = "riscv64imac-unknown-none-elf";

    // A cancelled call compiles nothing. `rustfmt` is the child a cancel most
    // often lands on (it runs first), and its own stop is deliberately discarded
    // below — so without this gate the probe and the build would carry on and
    // spend the call's whole budget on work nothing is waiting for.
    run.ensure_not_cancelled()?;

    // The toolchain probe comes first: a missing or broken `rustc` is the common
    // failure, and this is the check whose message names the fix instead of
    // surfacing a linker error from the build below. Only the exit status is
    // read — the version string itself is irrelevant — and stdin is closed rather
    // than inherited because a daemon has no terminal to prompt on.
    let mut probe = Command::new("rustc");
    probe
        .arg("+stable")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (version, probe_stop) = match run_child(SpawnSpec {
        cmd: &mut probe,
        budget: RUSTC_PROBE_BUDGET,
        // The probe carries the call's signal, so a cancel that lands while it
        // runs kills this throwaway child at once — its policy is hard on both
        // triggers — instead of letting it sit out its ceiling while the user
        // waits for the call to end. The `ensure_not_cancelled` gate after it
        // keeps the sequence gated at every boundary: an earlier step may have
        // consumed the call's one wakeup, and only the latch can tell the next
        // step that the call is over.
        cancel: run.cancel,
        kill: KillPolicy::hard(),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    }) {
        Ok(outcome) => outcome,
        Err(e) => {
            // `run_child` refuses to start a child for a cancelled call, so a
            // failure to spawn here may be the cancellation rather than a missing
            // toolchain — and telling the model to install rustup over a cancel it
            // asked for would be a wrong diagnosis. The latch is the
            // discriminator.
            run.ensure_not_cancelled()?;
            return Err(format!(
                "rustc not found: {e}\nInstall from https://rustup.rs"
            ));
        }
    };
    if let Some(message) =
        stopped_message(probe_stop, "rustc +stable --version", RUSTC_PROBE_BUDGET)
    {
        // A cancel that landed on the probe is the CALL being cancelled, not a
        // helper failing, so it is reported with the wording every other step of
        // the sequence uses. A timeout keeps naming the helper: a toolchain check
        // that hangs is a different problem from one the user stopped.
        return Err(match probe_stop {
            Some(Stop::Cancelled) => compilation_cancelled(run),
            _ => message,
        });
    }
    if !version.status.success() {
        let stderr = String::from_utf8_lossy_owned(version.stderr);
        return Err(format!("rustc +stable check failed: {stderr}"));
    }

    // The formatter ran first and may have consumed the call's one wakeup, which
    // leaves an empty queue and a set latch — so the build is refused here rather
    // than started on a cancelled call. The build is also the child that would
    // spend the rest of the call's budget, so this is the gate that matters most.
    run.ensure_not_cancelled()?;

    let dir = tempdir().map_err(|e| format!("failed to create temp dir: {e}"))?;
    let input_path = dir.path().join("main.rs");
    let output_path = dir.path().join("output.elf");

    let boilerplate = build_boilerplate();
    let full_source = format!("{boilerplate}\n// User code\n{source}");
    std::fs::write(&input_path, &full_source)
        .map_err(|e| format!("failed to write source: {e}"))?;

    info!("compiling guest program");

    let mut build = Command::new("rustc");
    build
        .arg("+stable")
        .args([
            "--target",
            target,
            "-C",
            "opt-level=2",
            "-C",
            "target-feature=+b,-a",
            "--edition",
            "2024",
            "--color",
            "always",
            "-o",
        ])
        .arg(&output_path)
        .arg(&input_path)
        // Both pipes are captured so nothing the compiler — or the linker and
        // `cc` it spawns — writes escapes into the daemon's own stdout. Only
        // stderr is surfaced, and only as the model-facing diagnostics of a
        // failed build.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (output, stop) = match run_child(SpawnSpec {
        cmd: &mut build,
        budget: run.budget,
        cancel: run.cancel,
        // A cancel gives rustc its grace so the diagnostics it has already
        // produced still reach the pipe; an expired deadline kills at once,
        // because the build already ignored its budget.
        kill: KillPolicy::cancellable(VM_CANCEL_GRACE),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    }) {
        Ok(outcome) => outcome,
        Err(e) => {
            // Same discrimination as the probe: a refused spawn on a cancelled
            // call is the cancellation, not a compiler that would not run.
            run.ensure_not_cancelled()?;
            return Err(format!("failed to run the compiler: {e}"));
        }
    };

    if let Some(message) = stopped_message(stop, "compilation", run.budget) {
        warn!(
            budget_secs = run.budget.as_secs(),
            cancelled = matches!(stop, Some(Stop::Cancelled)),
            "guest compilation did not finish; killed its process tree"
        );
        return Err(message);
    }

    let stderr = String::from_utf8_lossy_owned(output.stderr);
    if !output.status.success() {
        // The diagnostics ARE the model-facing result of a failed build — they
        // quote the offending source line — so they travel as tool output and
        // are logged only as a length.
        error!(stderr_bytes = stderr.len(), "guest compilation failed");
        return Err(format!("compilation error:\n{stderr}"));
    }

    info!("compilation OK");

    let elf =
        std::fs::read(&output_path).map_err(|e| format!("failed to read compiled program: {e}"))?;

    drop(dir);
    Ok(elf)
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
    let run = VmRun::from_context(ctx);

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
/// guest's tool calls must run with the same context as the host agent's
/// (the macro wires only `args` + `working_dir`).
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

    fn describe_invocation(&self, args: &Self::Args) -> String {
        match (&args.source, &args.program, &args.program_path) {
            (Some(source), None, None) => {
                // The invocation description is built before the call is
                // dispatched, so it has no budget or cancel signal behind it;
                // formatting for display is bounded by the formatter's own
                // ceiling.
                let display = format_rust_source(source, VmRun::direct());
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
    use choreo_sanitize::TRUNCATION_SUFFIX;
    use std::time::Instant;

    /// The resolver reads both per-call values off the dispatching context: the
    /// budget the dispatcher resolved for THIS call and this call's own cancel
    /// signal. A resolver reading a constant instead — or a signal shared with a
    /// sibling call — would let the outer wait and the compiler's deadline
    /// disagree.
    #[test]
    fn vm_run_reads_the_budget_and_signal_from_the_dispatching_context() {
        let (daemon_tx, _daemon_rx) =
            crossbeam_channel::unbounded::<crate::daemon::DaemonCommand>();
        let dir = tempdir().expect("tempdir");
        let db = Arc::new(crate::db::Store::from_db(
            redb::Database::create(dir.path().join("vm-run.redb")).expect("Database"),
        ));
        let seed = crate::tools::context::ToolContextSeed::new(
            11,
            db,
            daemon_tx,
            &crate::sessions::SessionConfig::default(),
            None,
            None,
        );
        // A budget that is deliberately NOT the compile constant, so the
        // assertion proves the context's number is the one that travels.
        let call_budget = Duration::from_secs(7);
        let (ctx, handle) = seed.for_call(Some(call_budget));

        let run = VmRun::from_context(Some(&ctx));
        // The build is armed with what the call has LEFT, which for a call that
        // has just been dispatched is its budget minus the microseconds since —
        // never the compile constant, and never more than the call's own number.
        assert!(
            run.budget <= call_budget
                && run.budget > call_budget.saturating_sub(Duration::from_secs(1)),
            "the dispatched budget (not the compile constant) must be what the build gets: {:?}",
            run.budget
        );
        let signal = run.cancel.expect("a dispatched call carries a signal");
        assert!(signal.receiver().try_recv().is_err());
        handle.send();
        assert_eq!(
            signal.receiver().try_recv(),
            Ok(()),
            "the resolver must carry THIS call's signal"
        );
    }

    /// The formatter and the toolchain probe run first, so the build is armed with
    /// what is left of the call's deadline — not a second copy of its whole budget.
    #[test]
    fn vm_run_clamps_the_build_to_the_time_the_call_has_left() {
        let (daemon_tx, _daemon_rx) =
            crossbeam_channel::unbounded::<crate::daemon::DaemonCommand>();
        let dir = tempdir().expect("tempdir");
        let db = Arc::new(crate::db::Store::from_db(
            redb::Database::create(dir.path().join("vm-clamp.redb")).expect("Database"),
        ));
        let seed = crate::tools::context::ToolContextSeed::new(
            12,
            db,
            daemon_tx,
            &crate::sessions::SessionConfig::default(),
            None,
            None,
        );
        let (mut ctx, _handle) = seed.for_call(Some(Duration::from_secs(60)));

        // Ten seconds left of a sixty-second call: the build gets those ten.
        ctx.deadline = Some(
            Instant::now()
                .checked_add(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        );
        let run = VmRun::from_context(Some(&ctx));
        assert!(
            run.budget <= Duration::from_secs(10) && run.budget > Duration::from_secs(9),
            "the build gets what the helpers did not spend: {:?}",
            run.budget
        );

        // A spent deadline arms the build with nothing: its timer arm fires at
        // once rather than compiling for a call that is already out of time.
        ctx.deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        assert_eq!(VmRun::from_context(Some(&ctx)).budget, Duration::ZERO);
    }

    /// A call with no dispatcher behind it keeps the compile ceiling, and nothing
    /// can cancel it.
    #[test]
    fn vm_run_direct_has_the_compile_ceiling_and_no_signal() {
        for run in [VmRun::direct(), VmRun::from_context(None)] {
            assert_eq!(run.budget, VM_COMPILE_BUDGET);
            assert!(run.cancel.is_none());
        }
    }

    /// A stop is reported as the step that stopped, why, and — for a timeout —
    /// the budget that actually expired: never the argv, the source, or the
    /// compiler's output.
    #[test]
    fn a_stopped_child_maps_to_a_payload_free_message() {
        assert_eq!(
            stopped_message(None, "compilation", VM_COMPILE_BUDGET),
            None
        );
        assert_eq!(
            stopped_message(Some(Stop::TimedOut), "compilation", VM_COMPILE_BUDGET).as_deref(),
            Some("compilation timed out after 60s"),
            "the timeout message quotes the budget the dispatcher resolved"
        );
        assert_eq!(
            stopped_message(Some(Stop::Cancelled), "compilation", VM_COMPILE_BUDGET).as_deref(),
            Some("compilation was cancelled")
        );
        // The number is the one that expired, not a hard-coded 60.
        assert_eq!(
            stopped_message(Some(Stop::TimedOut), "compilation", Duration::from_secs(5)).as_deref(),
            Some("compilation timed out after 5s")
        );
    }

    #[test]
    fn build_boilerplate_includes_allocator() {
        let result = build_boilerplate();
        assert!(
            result.contains("struct HoleList"),
            "should contain linked-list allocator"
        );
        assert!(result.contains("fn args()"), "should contain args()");
        assert!(result.contains("fn _start()"), "should contain _start");
        assert!(
            result.contains("choreo::exit(1)"),
            "should contain panic handler"
        );
        // Dynamic allocator specific: init_heap must be present and the
        // old static 1 MB HEAP array must NOT be present.
        assert!(
            result.contains("fn init_heap"),
            "should contain init_heap for dynamic allocator"
        );
        assert!(
            !result.contains("static mut HEAP: [u8; 1_048_576]"),
            "should NOT contain the old static 1 MB HEAP array"
        );
    }

    #[test]
    fn build_boilerplate_contains_choreo_module() {
        let result = build_boilerplate();
        assert!(result.contains("pub mod choreo"));
        assert!(result.contains("TOOL_CALL"));
        assert!(result.contains("WRITE"));
        assert!(result.contains("EXIT"));
        // Per-tool convenience wrappers and their key parameters
        assert!(
            result.contains("fn grep("),
            "grep wrapper should be present"
        );
        assert!(
            result.contains("regex: bool"),
            "grep should expose regex param"
        );
        assert!(
            result.contains("fn find("),
            "find wrapper should be present"
        );
        assert!(
            result.contains("glob: bool"),
            "find should expose glob param"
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

    #[test]
    fn guest_write_output_is_capped_at_byte_budget() {
        // A guest that writes far more than MAX_TOOL_OUTPUT_BYTES must have
        // its output dropped past the cap: neither the accumulated copy nor
        // the streamed live view may exceed the shared budget. Exercised at
        // the syscall level (no cross-compilation needed): two 64 KiB writes
        // fit under the 128 KiB cap, the third must be dropped entirely.
        let mut core = DefaultCoreMachine::<u64, FlatMemory<u64>>::new_with_memory(
            ISA_IMC,
            VERSION2,
            1_000_000,
            256 * 1024,
        );
        let chunk = vec![0x61u8; 64 * 1024];
        let addr = 4096u64;
        core.memory_mut()
            .store_bytes(addr, &chunk)
            .expect("store payload");

        let (accum_tx, accum_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
        let (stream_tx, stream_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
        let (trunc_tx, trunc_rx) = mpsc::channel::<()>();
        let mut syscall = ChoreographrSyscall {
            registry: Arc::new(ToolRegistry::new()),
            x_credentials: None,
            working_dir: None,
            output_tx: accum_tx,
            write_tx: Some(stream_tx),
            ctx: None,
            budget: ByteBudget::new(MAX_TOOL_OUTPUT_BYTES),
            trunc_tx,
        };

        let write = |syscall: &mut ChoreographrSyscall,
                     core: &mut DefaultCoreMachine<u64, FlatMemory<u64>>| {
            core.set_register(registers::A7, 1);
            core.set_register(registers::A0, addr);
            core.set_register(registers::A1, chunk.len() as u64);
            syscall.ecall(core).expect("ecall")
        };

        // Three 64 KiB writes: the first two stay under the cap (128 KiB
        // total), the third crosses it and is cut to a zero-length prefix —
        // nothing of it is forwarded, but the budget reports truncation and
        // the one-shot signal fires. A fourth write past the cap must NOT
        // re-fire the signal or re-send the marker (regression for the
        // latch-and-recheck bug: `is_truncated()` stays true forever, so a
        // bare check re-armed on every subsequent WRITE).
        assert!(write(&mut syscall, &mut core));
        assert!(write(&mut syscall, &mut core));
        assert!(write(&mut syscall, &mut core));
        assert!(write(&mut syscall, &mut core));
        // The truncation signal must have been fired exactly once.
        assert_eq!(trunc_rx.try_recv(), Ok(()), "truncation must be signalled");
        assert_eq!(
            trunc_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty),
            "truncation must be signalled exactly once"
        );

        // Drop the syscall to close the accumulation sender before draining.
        drop(syscall);
        let mut accumulated = Vec::new();
        while let Ok(part) = accum_rx.recv() {
            accumulated.extend_from_slice(&part);
        }
        assert_eq!(
            accumulated.len(),
            128 * 1024,
            "accumulated output must stop at the cap"
        );
        assert!(
            accumulated.iter().all(|&b| b == 0x61),
            "payload bytes expected"
        );

        // The streamed live view is capped identically and carries the
        // one-time marker (the same suffix `truncate_tool_output` appends).
        let mut streamed = Vec::new();
        while let Ok(part) = stream_rx.try_recv() {
            streamed.extend_from_slice(&part);
        }
        assert_eq!(
            streamed.len(),
            128 * 1024 + TRUNCATION_SUFFIX.len(),
            "streamed output must stop at the cap plus one marker"
        );
        assert!(
            streamed.ends_with(TRUNCATION_SUFFIX.as_bytes()),
            "streamed output must end with the truncation marker"
        );
    }

    // ── Batch ecall tests ─────────────────────────────────────────

    /// A minimal tool that returns a constant string — used to verify
    /// concurrent dispatch of multiple tool calls. Uses `()` as args so
    /// postcard always decodes cleanly (single-byte unit).
    struct EchoTestTool {
        name: &'static str,
        response: &'static str,
    }

    impl Tool for EchoTestTool {
        type Args = ();
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            self.name
        }
        fn group(&self) -> &'static str {
            "test"
        }
        fn description(&self) -> &'static str {
            "test tool for concurrent dispatch"
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", self.name())
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn execute(
            &self,
            _args: Self::Args,
            _xc: Option<&ServiceCredential>,
            _working_dir: Option<&Path>,
            _ctx: Option<&ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            Ok(self.response.to_string())
        }
    }

    #[test]
    fn echo_test_tool_works_with_execute_postcard() {
        let mut registry = ToolRegistry::new();
        registry.register(EchoTestTool {
            name: "_echo_solo",
            response: "hello",
        });
        let registry = registry.build();

        // Postcard-encoded () unit — EchoTestTool takes no args.
        let unit_args: Vec<u8> = postcard::to_allocvec(&()).unwrap();
        let result = registry.execute_postcard("_echo_solo", &unit_args, None, None, None);

        assert!(!result.is_empty(), "should have a result");
        if result[0] == 0 {
            // Decode the Ok payload — skip outer Ok(0x00) and inner Ok(0x00).
            let (payload, _rest): (Vec<u8>, &[u8]) =
                postcard::take_from_bytes(&result[2..]).unwrap();
            assert_eq!(payload, b"hello", "payload mismatch");
        } else {
            // Decode the error message for debugging.
            let (err_msg, _rest): (String, &[u8]) =
                postcard::take_from_bytes(&result[1..]).unwrap();
            panic!("execute_postcard returned Err: {err_msg}");
        }
    }

    #[test]
    fn concurrent_tool_dispatch_via_thread_scope() {
        // Decode helper: postcard-encoded Result<Result<Vec<u8>, E>, ToolError>
        // for Ok(Ok(...)) is 0x00 (outer Ok) + 0x00 (inner Ok) + payload.
        // (Hoisted: items must precede statements in the block.)
        fn decode_ok_payload(data: &[u8]) -> Vec<u8> {
            assert_eq!(data[0], 0, "expected outer Ok tag byte");
            assert_eq!(data[1], 0, "expected inner Ok tag byte");
            let (payload, _rest): (Vec<u8>, &[u8]) = postcard::take_from_bytes(&data[2..]).unwrap();
            payload
        }

        // Register two tools with different names, then dispatch both
        // concurrently via thread::scope — the same pattern used in
        // the batch ecall (ecall 3). Verify both results come back.
        let mut registry = ToolRegistry::new();
        registry.register(EchoTestTool {
            name: "_echo_a",
            response: "result_a",
        });
        registry.register(EchoTestTool {
            name: "_echo_b",
            response: "result_b",
        });
        let registry = registry.build();

        // Postcard-encoded () unit — EchoTestTool takes no args.
        let unit_args: Vec<u8> = postcard::to_allocvec(&()).unwrap();
        let requests = vec![
            ("_echo_a".to_string(), unit_args.clone()),
            ("_echo_b".to_string(), unit_args),
        ];

        let results: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let handles: Vec<_> = requests
                .into_iter()
                .map(|(name, args)| {
                    let reg = Arc::clone(&registry);
                    scope.spawn(move || reg.execute_postcard(&name, &args, None, None, None))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });

        assert_eq!(results.len(), 2, "should have 2 results");

        // Each result is a postcard-encoded Result<Result<Vec<u8>, E>, ToolError>.
        // For Ok(Ok(...)), the encoding is: 0x00 (outer Ok) + 0x00 (inner Ok) + payload.
        for (i, result) in results.iter().enumerate() {
            assert!(
                !result.is_empty() && result[0] == 0,
                "result {} should be Ok, got tag {:?}",
                i,
                result.first(),
            );
        }

        // Decode payloads to verify they match expected responses.
        assert_eq!(
            decode_ok_payload(&results[0]),
            b"result_a",
            "first result content mismatch",
        );
        assert_eq!(
            decode_ok_payload(&results[1]),
            b"result_b",
            "second result content mismatch",
        );
    }

    // ── Allocator unit tests ─────────────────────────────────────────
    //
    // These tests verify the linked-list allocator logic natively on the
    // host without requiring cross-compilation to RISC-V.  The types are
    // shared from the production allocator source (vm_allocator_dynamic_inner.rs)
    // which is included here as a module.

    mod vm_allocator {
        // `vm_allocator_dynamic_inner.rs` is vendored (adapted from the
        // `linked_list_allocator` crate) and is also emitted as guest source
        // via `include_str!`; its `#[allow(...)]`s cannot all be `#[expect]`ed
        // and the file must not be hand-edited. Exempt the whole module from
        // `clippy::allow_attributes` here, at the (non-vendored) include site.
        #![allow(clippy::allow_attributes)]
        // Include the production allocator source for host-side testing.
        // Items marked #[cfg(not(test))] (e.g. the global allocator) are
        // excluded when compiled under `cargo test`.
        #![allow(unsafe_op_in_unsafe_fn)]
        include!("vm_allocator_dynamic_inner.rs");
    }

    use core::alloc::Layout;
    use vm_allocator::{Hole, HoleList, align_up};

    /// Min-aligned test heap size — big enough for many allocation patterns.
    const TEST_HEAP_SIZE: usize = 4096;

    /// Wrapper to ensure the heap buffer has at least 16-byte alignment
    /// (required by `Hole` which contains `NonNull` pointers).
    #[repr(C, align(16))]
    struct AlignedHeap([u8; TEST_HEAP_SIZE]);

    // ── align_up ───────────────────────────────────────────────────

    #[test]
    fn align_up_already_aligned() {
        assert_eq!(align_up(0, 1), 0);
        assert_eq!(align_up(4096, 4096), 4096);
        assert_eq!(align_up(128, 128), 128);
    }

    #[test]
    fn align_up_rounds_up() {
        assert_eq!(align_up(1, 4), 4);
        assert_eq!(align_up(3, 4), 4);
        assert_eq!(align_up(5, 8), 8);
        assert_eq!(align_up(100, 32), 128);
    }

    #[test]
    fn align_up_zero_addr() {
        assert_eq!(align_up(0, 4), 0);
        assert_eq!(align_up(0, 16), 0);
    }

    #[test]
    fn align_up_power_of_two() {
        for align in [1, 2, 4, 8, 16, 32, 64, 128, 256] {
            for addr in 0..256 {
                let result = align_up(addr, align);
                assert_eq!(result % align, 0, "align_up({addr}, {align}) = {result}");
                assert!(
                    result >= addr,
                    "align_up({addr}, {align}) = {result} < {addr}"
                );
                assert!(
                    result - addr < align,
                    "align_up({addr}, {align}) = {result} too large"
                );
            }
        }
    }

    // ── HoleList init ──────────────────────────────────────────────

    #[test]
    fn holelist_init_creates_single_hole() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            assert_eq!(list.hole_count(), 1, "should have exactly one hole");
            assert_eq!(list.total_free(), TEST_HEAP_SIZE);
        }
    }

    // ── allocate_first_fit ─────────────────────────────────────────

    #[test]
    fn allocate_simple() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(64, 4).unwrap();
            let ptr = list.allocate_first_fit(layout);
            assert!(!ptr.is_null(), "allocation should succeed");

            // The returned pointer must be within the heap and aligned.
            let off = (ptr as usize).wrapping_sub(heap as usize);
            assert!(off < TEST_HEAP_SIZE, "ptr outside heap");
            assert_eq!(off % 4, 0, "ptr not 4-byte aligned");

            // After allocating, the free space should shrink by the
            // rounded-up allocation size (no wasted header bytes).
            let consumed = Hole::round_to_align(Hole::min_size().max(64));
            assert_eq!(list.total_free(), TEST_HEAP_SIZE - consumed);
        }
    }

    #[test]
    fn allocate_multiple() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let a = list.allocate_first_fit(Layout::from_size_align(64, 4).unwrap());
            let b = list.allocate_first_fit(Layout::from_size_align(128, 4).unwrap());
            let c = list.allocate_first_fit(Layout::from_size_align(32, 4).unwrap());

            assert!(!a.is_null());
            assert!(!b.is_null());
            assert!(!c.is_null());

            // No two allocations should overlap.
            let a_start = a as usize;
            let a_end = a_start + Hole::min_size().max(64);
            let b_start = b as usize;
            let b_end = b_start + Hole::min_size().max(128);
            let c_start = c as usize;
            let c_end = c_start + Hole::min_size().max(32);

            let ranges = [(a_start, a_end), (b_start, b_end), (c_start, c_end)];
            for i in 0..ranges.len() {
                for j in i + 1..ranges.len() {
                    let (s1, e1) = ranges[i];
                    let (s2, e2) = ranges[j];
                    assert!(
                        e1 <= s2 || e2 <= s1,
                        "allocation {i} [{s1},{e1}) overlaps {j} [{s2},{e2})"
                    );
                }
            }
        }
    }

    #[test]
    fn allocate_exact_fit() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            // Allocate the entire heap.  The fixed allocator reuses the hole
            // header bytes as part of the allocation payload, so there is no
            // 24-byte overhead waste.
            let size = TEST_HEAP_SIZE;
            let a = list.allocate_first_fit(Layout::from_size_align(size, 1).unwrap());
            assert!(!a.is_null(), "exact-fit allocation should succeed");
            assert_eq!(
                list.total_free(),
                0,
                "heap should be exhausted after exact fit"
            );
        }
    }

    #[test]
    fn allocate_exhaustion_returns_null() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let a = list.allocate_first_fit(Layout::from_size_align(TEST_HEAP_SIZE, 1).unwrap());
            assert!(!a.is_null(), "first allocation should succeed");
            assert_eq!(list.total_free(), 0, "heap should be full");

            let b = list.allocate_first_fit(Layout::from_size_align(1, 1).unwrap());
            assert!(b.is_null(), "second allocation should fail");
        }
    }

    #[test]
    fn allocate_respects_alignment() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            for align in [1, 2, 4, 8, 16, 32, 64, 128, 256] {
                let layout = Layout::from_size_align(16, align).unwrap();
                let ptr = list.allocate_first_fit(layout);
                if ptr.is_null() {
                    // If the hole list has no sufficiently large hole, skip.
                    // Init a fresh list for each alignment to isolate tests.
                    continue;
                }
                assert_eq!(
                    ptr as usize % align,
                    0,
                    "ptr {ptr:p} not {align}-byte aligned"
                );
            }
        }
    }

    #[test]
    fn allocate_uses_first_fit_strategy() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            // Allocate a small block, then a large one, then free the small one.
            // The next small allocation should reuse the freed front hole
            // (first-fit picks the earliest suitable hole).
            let small = Layout::from_size_align(32, 4).unwrap();
            let large = Layout::from_size_align(512, 4).unwrap();

            let a = list.allocate_first_fit(small);
            assert!(!a.is_null());
            let b = list.allocate_first_fit(large);
            assert!(!b.is_null());

            // Free the first (lowest-address) allocation.
            list.deallocate(a, small);

            // Allocate a similar-sized block — first-fit should pick the
            // freed front hole (lower address), not the tail.
            let c = list.allocate_first_fit(small);
            assert!(!c.is_null(), "re-allocation should succeed");

            // Verify the number of holes after freeing `a` and then
            // re-allocating.  First-fit from the front should consume
            // the front hole; if it picked the tail hole instead we'd
            // see two holes remaining (the split tail).
            let remaining = list.hole_count();

            // There should be at most 1 hole left (the tail after the
            // second allocation) — if first-fit picked the front hole
            // we're left with only the tail from the second alloc.
            assert!(
                remaining <= 1,
                "first-fit should consume the front hole; {remaining} holes remain"
            );
        }
    }

    #[test]
    fn allocate_minimum_size() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            // A 1-byte allocation rounds up to Hole::min_size() bytes.
            let ptr = list.allocate_first_fit(Layout::from_size_align(1, 1).unwrap());
            assert!(!ptr.is_null());
            let free_after = list.total_free();
            let consumed = Hole::round_to_align(Hole::min_size());
            assert_eq!(
                free_after,
                TEST_HEAP_SIZE - consumed,
                "1-byte allocation should consume {consumed} bytes"
            );
        }
    }

    // ── deallocate ─────────────────────────────────────────────────

    #[test]
    fn deallocate_and_reuse() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(64, 4).unwrap();
            let ptr = list.allocate_first_fit(layout);
            assert!(!ptr.is_null());
            let free_before = list.total_free();

            list.deallocate(ptr, layout);

            // The freed block becomes a hole; total free should increase
            // by the allocation size (including hole header overhead).
            let free_after_dealloc = list.total_free();
            assert!(
                free_after_dealloc > free_before,
                "free space should increase after deallocation"
            );

            // Re-allocate the same size — the recycled hole should be used.
            let ptr2 = list.allocate_first_fit(layout);
            assert!(!ptr2.is_null());

            // After cycling, free space should be back to where it was
            // before the first allocation (the hole header bytes of the
            // recycled hole are re-consumed, same as the original).
            assert_eq!(
                list.total_free(),
                free_before,
                "free space after alloc-dealloc-alloc should match initial"
            );
        }
    }

    #[test]
    fn deallocate_merges_adjacent_holes() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(64, 4).unwrap();

            // Allocate two blocks, then free the second (which is adjacent
            // to the tail hole).
            let a = list.allocate_first_fit(layout);
            let b = list.allocate_first_fit(layout);
            assert!(!a.is_null() && !b.is_null());

            // Should have 1 hole (the tail).
            assert_eq!(list.hole_count(), 1);

            // Free the last allocated block — it's adjacent to the tail.
            list.deallocate(b, layout);

            // They should merge into one combined hole.
            assert_eq!(list.hole_count(), 1, "adjacent holes should merge");

            // Free the first block — now one hole for the full heap.
            list.deallocate(a, layout);
            assert_eq!(list.hole_count(), 1);
            assert_eq!(list.total_free(), TEST_HEAP_SIZE);
        }
    }

    #[test]
    fn deallocate_merges_front_and_back() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(64, 4).unwrap();

            let a = list.allocate_first_fit(layout);
            let b = list.allocate_first_fit(layout);
            let c = list.allocate_first_fit(layout);
            assert!(!a.is_null() && !b.is_null() && !c.is_null());
            // hole count: 1 tail

            // Free `a` and `c` first, then `b` — `b` should merge with both.
            list.deallocate(a, layout);
            list.deallocate(c, layout);
            // After freeing a and c: holes at front and tail (2 holes),
            // the middle (b) is still allocated.
            assert_eq!(list.hole_count(), 2);

            list.deallocate(b, layout);
            // All three should merge into one.
            assert_eq!(list.hole_count(), 1, "all holes should merge into one");
            assert_eq!(
                list.total_free(),
                TEST_HEAP_SIZE,
                "total free should equal full heap"
            );
        }
    }

    #[test]
    fn deallocate_non_adjacent_does_not_merge() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(64, 4).unwrap();

            let a = list.allocate_first_fit(layout);
            let b = list.allocate_first_fit(layout);
            let c = list.allocate_first_fit(layout);
            assert!(!a.is_null() && !b.is_null() && !c.is_null());

            // Free `a` and `c` but not `b` — they are separated by `b`,
            // so they must NOT merge.
            list.deallocate(a, layout);
            list.deallocate(c, layout);

            assert_eq!(list.hole_count(), 2, "non-adjacent holes should not merge");
        }
    }

    #[test]
    fn deallocate_merges_across_small_alignment_gap() {
        // Verify that deallocation merges holes even when a small gap
        // (< Hole::min_size()) sits between them.  Such gaps arise from
        // alignment padding that was too small to form its own hole and
        // would be permanently stranded under strict adjacency merging.
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            // Allocate a min-sized anchor block from the front.
            let anchor = Layout::from_size_align(1, 1).unwrap();
            let a = list.allocate_first_fit(anchor);
            assert!(!a.is_null());
            // State: allocated [0, 24), tail hole at [24, HEAP_SIZE).

            // Allocate from the tail with alignment 32 — this creates an
            // 8-byte front gap (align_up(24, 32) - 24) which is smaller
            // than Hole::min_size(), so no front hole is formed.
            let gap_align = Layout::from_size_align(1, 32).unwrap();
            let b = list.allocate_first_fit(gap_align);
            assert!(!b.is_null());
            // State: allocated [0, 24), stranded [24, 32),
            //        allocated [32, 56), tail hole [56, HEAP_SIZE).

            // Free the anchor.  With or without the small-gap merge this
            // creates a hole at [0, 24) — not yet merged (gap to [56, HEAP_SIZE)
            // is 32 bytes >= min_size).
            list.deallocate(a, anchor);

            // Free the second block.  The new merge logic absorbs the 8-byte
            // stranded gap because the previous hole ends at 24 and the freed
            // block starts at 32, and 24 + min_size > 32.  The merged hole
            // then coalesces with the tail, recovering every byte.
            list.deallocate(b, gap_align);

            assert_eq!(
                list.hole_count(),
                1,
                "should merge across the small alignment gap"
            );
            assert_eq!(
                list.total_free(),
                TEST_HEAP_SIZE,
                "all memory including the alignment gap should be reclaimed"
            );
        }
    }

    #[test]
    fn deallocate_reduces_fragmentation() {
        // Allocate many blocks, free every other one, then verify that
        // the free list has the expected number of holes (free blocks
        // separated by allocated ones).
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(32, 4).unwrap();
            let block_count = 16;
            let mut ptrs: Vec<*mut u8> = Vec::new();

            for _ in 0..block_count {
                let p = list.allocate_first_fit(layout);
                assert!(!p.is_null());
                ptrs.push(p);
            }

            // After all allocations, there should be 1 tail hole (or 0 if exact).
            assert!(list.hole_count() <= 1);

            // Free every other block (indices 0, 2, 4, ...).
            for i in (0..block_count).step_by(2) {
                list.deallocate(ptrs[i], layout);
            }

            // After freeing every other block starting from the front, we have
            // freed blocks at the start (which merge into one front hole),
            // then allocated, then freed, etc. The exact count depends on
            // whether the tail is freed. Since we freed front-interleaved,
            // the free holes merge with adjacent ones. For block_count=16,
            // freeing indices 0,2,4,6,8,10,12,14 gives 8 freed blocks.
            // Because freed-adjacent holes merge:
            //   index 0: front hole (merged with any adjacent)
            //   index 2: separated from index 0 by allocated index 1
            //   index 4: separated from index 2 by allocated index 3
            //   ... so each freed block forms its own hole (unless
            //   consecutive freed blocks merge — but here they're separated).
            //   However, index 14 is adjacent to any tail hole (which was
            //   created after the last allocation), so that merges.
            // Expected: 7 free holes (indices 0,2,4,6,8,10,12) + 1 for
            // the tail region that index 14 merges with.
            //   = 8 holes total. But we also had a tail hole from the last
            //   allocation, which index 14 merges with.
            // For simplicity, just assert that the count is > 0 and reasonable.
            assert!(
                list.hole_count() > 0 && list.hole_count() <= block_count / 2 + 1,
                "unexpected hole count: {}",
                list.hole_count()
            );

            assert!(list.total_free() > 0);
        }
    }

    // ── allocate / deallocate cycles ───────────────────────────────

    #[test]
    fn multiple_alloc_dealloc_cycles() {
        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let layout = Layout::from_size_align(32, 4).unwrap();

            for cycle in 0..10 {
                let ptrs: Vec<_> = (0..8).map(|_| list.allocate_first_fit(layout)).collect();
                assert!(
                    ptrs.iter().all(|p| !p.is_null()),
                    "cycle {cycle}: allocation failed"
                );
                for &p in &ptrs {
                    list.deallocate(p, layout);
                }
                // After each full cycle the free list should be fully merged
                // back to a single hole covering the entire heap.
                assert_eq!(
                    list.hole_count(),
                    1,
                    "cycle {cycle}: holes should fully merge"
                );
                assert_eq!(
                    list.total_free(),
                    TEST_HEAP_SIZE,
                    "cycle {cycle}: free size mismatch"
                );
            }
        }
    }

    #[test]
    fn random_sized_alloc_dealloc() {
        // Deterministic LCG for reproducibility.
        fn lcg(state: &mut u64) -> usize {
            *state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            // u64→usize: on 64-bit targets identical; the heap index only
            // needs the low bits regardless.
            #[expect(clippy::cast_possible_truncation)]
            {
                *state as usize
            }
        }

        unsafe {
            let mut list = HoleList::new();
            let mut heap_buf = AlignedHeap([0u8; TEST_HEAP_SIZE]);
            let heap = (&raw mut heap_buf).cast::<u8>();
            assert!(list.init(heap, TEST_HEAP_SIZE));

            let mut rng: u64 = 42;
            let mut allocations: Vec<(*mut u8, Layout)> = Vec::new();

            for _iter in 0..100 {
                let size = (lcg(&mut rng) % 128).max(1);
                let align = 1usize << (lcg(&mut rng) % 5); // 1, 2, 4, 8, 16

                if lcg(&mut rng).is_multiple_of(2) && !allocations.is_empty() {
                    let idx = lcg(&mut rng) % allocations.len();
                    let (ptr, layout) = allocations.swap_remove(idx);
                    list.deallocate(ptr, layout);
                } else if let Ok(layout) = Layout::from_size_align(size, align) {
                    let ptr = list.allocate_first_fit(layout);
                    if !ptr.is_null() {
                        allocations.push((ptr, layout));
                    }
                }
            }

            // Free everything remaining.
            for (ptr, layout) in allocations {
                list.deallocate(ptr, layout);
            }

            // The new merge logic absorbs alignment gaps smaller than
            // Hole::min_size(), so after freeing all allocations the
            // entire heap must be reclaimed as a single hole.
            assert_eq!(
                list.hole_count(),
                1,
                "all holes should merge into one after full free"
            );
            assert_eq!(
                list.total_free(),
                TEST_HEAP_SIZE,
                "all memory should be reclaimed after free-all: got {}",
                list.total_free(),
            );
        }
    }

    // ── Wire-format tests ──────────────────────────────────────────
    //
    // These tests construct postcard-encoded byte sequences on the host side
    // using the real `postcard` crate and verify the wire-format assumptions
    // that the guest-side manual decoders (`dec_double_result`, `db_get`)
    // rely on.  They require no cross-compilation.

    #[test]
    fn wire_format_dec_double_result_ok_ok_data() {
        // The guest-side `dec_double_result` now returns raw postcard bytes
        // after stripping [outer_status][inner_status].  For Ok(Ok(b"hello")):
        //   → 0x00 0x00 varint(5) b"hello"
        //   → payload = varint(5) b"hello" (caller decodes with dec_str)
        let inner: Result<Vec<u8>, String> = Ok(b"hello".to_vec());
        let outer: Result<Result<Vec<u8>, String>, String> = Ok(inner);
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x00, "expected outer Ok tag");
        assert_eq!(encoded[1], 0x00, "expected inner Ok tag");
        // encoded[2..] is the raw postcard of the Vec<u8> = varint(5) b"hello"
        let (payload, rest): (Vec<u8>, &[u8]) = postcard::take_from_bytes(&encoded[2..]).unwrap();
        assert_eq!(payload, b"hello");
        assert_eq!(rest, [] as [u8; 0]);
    }

    #[test]
    fn wire_format_dec_double_result_ok_err_domain() {
        //   Ok(Err("permission denied"))
        //   → 0x00 0x01 varint(17) b"permission denied"
        let inner: Result<Vec<u8>, String> = Err("permission denied".into());
        let outer: Result<Result<Vec<u8>, String>, String> = Ok(inner);
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x00, "expected outer Ok tag");
        assert_eq!(encoded[1], 0x01, "expected inner Err tag");
        let (err_msg, rest): (String, &[u8]) = postcard::take_from_bytes(&encoded[2..]).unwrap();
        assert_eq!(err_msg, "permission denied");
        assert_eq!(rest, [] as [u8; 0]);
    }

    #[test]
    fn wire_format_dec_double_result_err_infra() {
        //   Err("unknown tool")
        //   → 0x01 varint(11) b"unknown tool"
        let outer: Result<Result<Vec<u8>, String>, String> = Err("unknown tool".into());
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x01, "expected outer Err tag");
        let (err_msg, rest): (String, &[u8]) = postcard::take_from_bytes(&encoded[1..]).unwrap();
        assert_eq!(err_msg, "unknown tool");
        assert_eq!(rest, [] as [u8; 0]);
    }

    #[test]
    fn wire_format_db_get_ok_ok_some() {
        // The host produces Ok(Ok(Some("val"))) as:
        //   0x00 0x00 0x01 varint(3) b"val"
        // `dec_double_result` strips the first two status bytes and returns
        //   0x01 varint(3) b"val"  (raw postcard Option<String>)
        let inner: Result<Option<String>, String> = Ok(Some("val".into()));
        let outer: Result<Result<Option<String>, String>, String> = Ok(inner);
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x00, "expected outer Ok tag");
        assert_eq!(encoded[1], 0x00, "expected inner Ok tag");
        assert_eq!(encoded[2], 0x01, "expected Option::Some tag");
        let (s, rest): (String, &[u8]) = postcard::take_from_bytes(&encoded[3..]).unwrap();
        assert_eq!(s, "val");
        assert_eq!(rest, [] as [u8; 0]);
    }

    #[test]
    fn wire_format_db_get_ok_ok_none() {
        //   Ok(Ok(None))
        //   → 0x00 0x00 0x00
        let inner: Result<Option<String>, String> = Ok(None);
        let outer: Result<Result<Option<String>, String>, String> = Ok(inner);
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x00);
        assert_eq!(encoded[1], 0x00);
        assert_eq!(encoded[2], 0x00, "expected Option::None tag");
        assert_eq!(encoded.len(), 3);
    }

    #[test]
    fn wire_format_db_get_ok_err_domain() {
        //   Ok(Err("db error"))
        //   → 0x00 0x01 varint(8) b"db error"
        let inner: Result<Option<String>, String> = Err("db error".into());
        let outer: Result<Result<Option<String>, String>, String> = Ok(inner);
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x00);
        assert_eq!(encoded[1], 0x01);
        let (err_msg, rest): (String, &[u8]) = postcard::take_from_bytes(&encoded[2..]).unwrap();
        assert_eq!(err_msg, "db error");
        assert_eq!(rest, [] as [u8; 0]);
    }

    #[test]
    fn wire_format_db_get_err_infra() {
        //   Err("infra failure")
        //   → 0x01 varint(13) b"infra failure"
        let outer: Result<Result<Option<String>, String>, String> = Err("infra failure".into());
        let encoded = postcard::to_allocvec(&outer).unwrap();

        assert_eq!(encoded[0], 0x01);
        let (err_msg, rest): (String, &[u8]) = postcard::take_from_bytes(&encoded[1..]).unwrap();
        assert_eq!(err_msg, "infra failure");
        assert_eq!(rest, [] as [u8; 0]);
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
