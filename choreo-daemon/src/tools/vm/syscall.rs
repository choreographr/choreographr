//! The guest ecall handler: the one door from a running guest into the host.
//!
//! The machine has no host syscall passthrough, so every effect a guest has
//! arrives here as one of the choreographr ABI calls — `TOOL_CALL` (0), `WRITE`
//! (1) and `BATCH_TOOL_CALL` (3), with Linux `EXIT` (93) handled by the machine
//! itself. Tool calls dispatch by registry name with the *caller's* credentials,
//! working directory and context, and guest `WRITE` output is charged against the
//! shared output budget before it reaches the accumulator or the live stream.

use crate::tools::ToolRegistry;
use choreo_keystore::ServiceCredential;
use choreo_sanitize::ByteBudget;
use ckb_vm::{
    CoreMachine, DefaultCoreMachine, Error as VmError, FlatMemory, Syscalls, memory::Memory,
    registers,
};
use crossbeam_channel;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use tracing::{debug, trace};

pub(super) struct ChoreographrSyscall {
    pub(super) registry: Arc<ToolRegistry>,
    pub(super) x_credentials: Option<ServiceCredential>,
    pub(super) working_dir: Option<PathBuf>,
    pub(super) output_tx: crossbeam_channel::Sender<Vec<u8>>,
    pub(super) write_tx: Option<crossbeam_channel::Sender<Vec<u8>>>,
    /// The dispatching call's context, derived once by
    /// [`ToolContext::for_nested_call`](crate::tools::context::ToolContext::for_nested_call)
    /// because a guest's tool call runs inline in the tool call that started the
    /// VM. It shares that call's cooperative cancel flag, budget and deadline,
    /// and carries a latched-only copy of its cancel signal — so a guest child
    /// refuses to start once the parent is cancelled, while a guest child already
    /// running is bounded only by the budget: the copy has no wakeup, because a
    /// second receiver would split the parent's.
    pub(super) ctx: Option<crate::tools::context::ToolContext>,
    /// Shared byte budget for guest WRITE output (accumulated and streamed
    /// copies both draw from it). Keeps the first
    /// [`MAX_TOOL_OUTPUT_BYTES`](crate::tools::MAX_TOOL_OUTPUT_BYTES)
    /// bytes with a fitting prefix — the same "first N bytes + one marker"
    /// contract as the shell streaming paths — so a guest that emits
    /// unbounded output cannot balloon daemon memory or the client's live
    /// display past the shared budget.
    pub(super) budget: ByteBudget,
    /// One-shot signal fired the first time a guest WRITE is cut at the byte
    /// budget. Message-passing (per AGENTS.md): the syscall holds the sender,
    /// the runner holds the receiver, and the signal is read once after the
    /// machine exits, so the finish footer can carry the truncation marker
    /// without polluting the capped body.
    pub(super) trunc_tx: mpsc::Sender<()>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{MAX_TOOL_OUTPUT_BYTES, Tool, ToolExecError, context::ToolContext};
    use choreo_sanitize::TRUNCATION_SUFFIX;
    use ckb_vm::{ISA_IMC, SupportMachine, machine::VERSION2};
    use std::path::Path;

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
}
