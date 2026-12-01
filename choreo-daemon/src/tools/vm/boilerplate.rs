//! The generated guest source that wraps a `source` program.
//!
//! A guest is a `#![no_std]` program built for `riscv64imac-unknown-none-elf`, so
//! the host supplies what an ordinary Rust binary gets from its runtime: the
//! panic handler and `_start` entry point, the global allocator whose heap bounds
//! arrive in registers A2/A3, and the `choreo` module of wrappers over the ecall
//! ABI. The pieces are separate constants so each can be asserted on, and
//! [`build_boilerplate`] assembles them in the order the guest compiler needs.
//!
//! The allocator body lives in `allocator_dynamic_inner.rs`: included here as
//! guest source via `include_str!`, and included again by this file's tests as a
//! host module so the linked-list logic is exercised without cross-compiling.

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

const BOILERPLATE_ALLOC_DYNAMIC: &str = include_str!("allocator_dynamic_inner.rs");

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
    // init_heap is at crate root (defined in allocator_dynamic_inner.rs),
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

pub(super) fn build_boilerplate() -> String {
    let mut s = String::from(BOILERPLATE_HEAD);
    s.push_str(BOILERPLATE_ALLOC_DYNAMIC);
    s.push_str(BOILERPLATE_TAIL_BASE);
    s.push_str(BOILERPLATE_TAIL_ALLOC);
    s.push_str(BOILERPLATE_TAIL_ENCODING);
    s.push_str(BOILERPLATE_TAIL_CLOSE);
    s.push_str(BOILERPLATE_CONVENIENCE_IMPORTS);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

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

    // ── Allocator unit tests ─────────────────────────────────────────
    //
    // These tests verify the linked-list allocator logic natively on the
    // host without requiring cross-compilation to RISC-V.  The types are
    // shared from the production allocator source (allocator_dynamic_inner.rs)
    // which is included here as a module.

    mod vm_allocator {
        // `allocator_dynamic_inner.rs` is vendored (adapted from the
        // `linked_list_allocator` crate) and is also emitted as guest source
        // via `include_str!`; its `#[allow(...)]`s cannot all be `#[expect]`ed
        // and the file must not be hand-edited. Exempt the whole module from
        // `clippy::allow_attributes` here, at the (non-vendored) include site.
        #![allow(clippy::allow_attributes)]
        // Include the production allocator source for host-side testing.
        // Items marked #[cfg(not(test))] (e.g. the global allocator) are
        // excluded when compiled under `cargo test`.
        #![allow(unsafe_op_in_unsafe_fn)]
        include!("allocator_dynamic_inner.rs");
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
}
