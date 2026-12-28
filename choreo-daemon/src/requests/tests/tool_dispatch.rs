//! tool dispatch tests (see the parent `tests` module).

use super::*;

#[test]
fn execute_tool_normal_completion() {
    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let (result, cancelled, _cmd_rx) = run_exec_tool(
        FastTestTool,
        "_test_fast",
        "{}",
        Some(Duration::from_secs(60)),
        Duration::from_secs(60),
        &cancel_rx,
    );
    assert!(!result.is_error, "expected success: {}", result.content);
    assert!(result.content.contains("fast result"), "{}", result.content);
    assert!(!cancelled, "completion must not report a cancel");
}

#[test]
fn execute_tool_cancelled_before_execution() {
    let (cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    cancel_tx.send(()).expect("send cancel");
    drop(cancel_tx);

    // A blocking tool makes the outcome deterministic: the cancel is
    // pre-sent, so the wait-loop's biased cancel arm fires first and,
    // with the tool still running, the "cancelled" output is produced
    // (a just-completed fast tool could otherwise race the cancel drain
    // and return its real result alongside the sticky cancel flag).
    let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
    let (result, cancelled, _cmd_rx) = run_exec_tool(
        BlockingTestTool {
            proceed: std::sync::Mutex::new(Some(proceed_rx)),
        },
        "_test_blocking",
        "{}",
        Some(Duration::from_secs(60)),
        Duration::from_secs(60),
        &cancel_rx,
    );
    assert!(result.is_error, "expected error: {}", result.content);
    assert!(result.content.contains("cancelled"), "{}", result.content);
    // The wait observed the cancellation signal; the caller must stop the
    // request (the sticky-cancel contract).
    assert!(cancelled, "cancel must be reported to the caller");
    // The serial path now carries the invocation description onto the
    // synthesized cancel output (the concurrent path always did), so the
    // transcript renders the same invocation context for both phases.
    assert_eq!(result.invocation_description, "test invocation");

    // Release the still-blocked tool so its execution thread exits.
    drop(proceed_tx);
}

#[test]
fn execute_tool_timeout() {
    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let (proceed_tx, proceed_rx) = mpsc::channel::<()>();

    // A zero-duration timeout is deterministic: `crossbeam_channel::after`
    // with a deadline that is already in the past is immediately ready in
    // the biased select's fast path (the `at` flavor's `try_recv` checks
    // `Instant::now() >= delivery_time`), so the deadline arm fires
    // without any time-based wait — no sleeps in unit tests (AGENTS.md).
    // The blocking tool can never win the race (it has not finished), and
    // no cancel is pending, so the deadline arm is the only ready one.
    let (result, cancelled, _cmd_rx) = run_exec_tool(
        BlockingTestTool {
            proceed: std::sync::Mutex::new(Some(proceed_rx)),
        },
        "_test_blocking",
        "{}",
        Some(Duration::ZERO),
        Duration::ZERO,
        &cancel_rx,
    );

    assert!(result.is_error, "expected error: {}", result.content);
    assert!(result.content.contains("timed out"), "{}", result.content);
    assert!(!cancelled, "a timeout is not a cancellation");

    drop(proceed_tx);
}

#[test]
fn execute_tool_timeout_message_names_the_budget() {
    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let (proceed_tx, proceed_rx) = mpsc::channel::<()>();

    // The wait is armed with a ZERO deadline (immediately ready in the biased
    // fast path, so nothing sleeps) while the call's budget is a distinct
    // non-zero number: the message can only say 2s by reading the budget, since
    // the deadline this wait armed was zero.
    let (result, cancelled, _cmd_rx) = run_exec_tool(
        BlockingTestTool {
            proceed: std::sync::Mutex::new(Some(proceed_rx)),
        },
        "_test_blocking",
        "{}",
        Some(Duration::from_secs(2)),
        Duration::ZERO,
        &cancel_rx,
    );

    assert!(result.is_error, "expected error: {}", result.content);
    assert!(
        result.content.contains("timed out after 2 s"),
        "the message must name the call's budget, not the deadline: {}",
        result.content
    );
    assert!(!cancelled, "a timeout is not a cancellation");

    drop(proceed_tx);
}

// -- drain_queued_or_synthesize tests ---------------------------------
//
// Deterministic: each test fully populates (or deliberately leaves
// empty / disconnects) the exec channel before calling the function, so
// the outcome is fully ordered — no time-based waits (AGENTS.md).

#[test]
fn drain_queued_result_beats_stop_message() {
    // A result that queued in the same instant the stop fired must win
    // over the synthesized stop message — the finish-vs-stop race is
    // resolved in favor of the real outcome.
    let (tx, rx) = crossbeam_channel::unbounded::<Result<ToolOutput, ToolError>>();
    tx.send(Ok(ToolOutput {
        content: "real result".into(),
        invocation_description: "real desc".into(),
        ..Default::default()
    }))
    .expect("send result");

    let (output, cancelled) = drain_queued_or_synthesize(
        "_test",
        std::time::Instant::now(),
        "test invocation",
        &rx,
        "tool '_test' cancelled".to_string(),
        true,
    );
    assert_eq!(output.content, "real result");
    assert!(!output.is_error);
    assert_eq!(output.invocation_description, "real desc");
    // The sticky-cancel flag still travels with a drained result: the
    // cancel signal was consumed, so the caller must stop the request.
    assert!(cancelled, "sticky cancel must survive a drained result");
}

#[test]
fn drain_queued_empty_synthesizes_stop_message() {
    // No result queued (sender alive, tool still running): the stop
    // message is synthesized with the caller's invocation description.
    let (_tx, rx) = crossbeam_channel::unbounded::<Result<ToolOutput, ToolError>>();
    let (output, cancelled) = drain_queued_or_synthesize(
        "_test",
        std::time::Instant::now(),
        "test invocation",
        &rx,
        "tool '_test' timed out after 1 m".to_string(),
        false,
    );
    assert_eq!(output.content, "tool '_test' timed out after 1 m");
    assert!(output.is_error);
    assert_eq!(output.invocation_description, "test invocation");
    assert!(!cancelled, "a timeout is not a request cancel");
}

#[test]
fn drain_queued_disconnected_reports_panic_not_stop() {
    // The execution thread died (sender dropped) at the stop instant: the
    // real cause is a panic, not the stop message — a deadline/cancel arm
    // must not mislabel a dead execution thread as "timed out" or
    // "cancelled".
    let (tx, rx) = crossbeam_channel::unbounded::<Result<ToolOutput, ToolError>>();
    drop(tx);
    let (output, cancelled) = drain_queued_or_synthesize(
        "_test",
        std::time::Instant::now(),
        "test invocation",
        &rx,
        "tool '_test' cancelled".to_string(),
        true,
    );
    assert_eq!(output.content, "tool execution thread panicked");
    assert!(output.is_error);
    assert_eq!(output.invocation_description, "test invocation");
    assert!(cancelled, "sticky flag still applies on the panic path");
}

#[test]
fn execute_tool_forwards_streaming_output() {
    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let (result, cancelled, cmd_rx) = run_exec_tool(
        StreamingTestTool,
        "_test_streaming",
        "{}",
        Some(Duration::from_secs(60)),
        Duration::from_secs(60),
        &cancel_rx,
    );

    assert!(!result.is_error, "expected success: {}", result.content);
    assert!(
        result.content.contains("streaming done"),
        "{}",
        result.content
    );
    assert!(!cancelled, "completion must not report a cancel");

    // The invocation description is no longer streamed as a chunk (it
    // rides on ToolCallStarted + the seeded placeholder); the only chunk
    // is the tool's own payload from execute_streaming.
    match cmd_rx.recv() {
        Ok(SessionCommand::Broadcast(DaemonMessageType::Session {
            event: SessionEvent::ToolResultChunk { data, .. },
            ..
        })) => {
            assert_eq!(data, b"streamed payload");
        }
        Ok(_other) => panic!("expected ToolResultChunk, got unexpected SessionCommand"),
        Err(e) => panic!("channel disconnected while waiting for streaming output: {e}"),
    }
}

// -- forwarding-thread tests -----------------------------------------
//
// These exercise `spawn_forwarding_thread` directly and deterministically:
// the returned `JoinHandle` lets the test observe thread exit without any
// time-based waits (AGENTS.md forbids sleeps in unit tests).

#[test]
fn forwarding_thread_drains_queued_output_before_kill() {
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<SessionCommand>();
    let (output_tx, output_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
    let (kill_tx, kill_rx) = crossbeam_channel::unbounded::<()>();

    let handle = spawn_forwarding_thread(cmd_tx, 1, 1, "call_1".into(), output_rx, kill_rx);

    // Queue a chunk and then a kill back-to-back. The test sends the chunk
    // BEFORE the kill, so the forwarder can never observe the kill arm as
    // ready while the output arm is still pending — the biased select
    // (output first) must therefore forward the chunk before honoring the
    // kill, in any interleaving.
    output_tx
        .send(b"queued chunk".to_vec())
        .expect("send chunk");
    kill_tx.send(()).expect("send kill");

    match cmd_rx.recv() {
        Ok(SessionCommand::Broadcast(DaemonMessageType::Session {
            event: SessionEvent::ToolResultChunk { data, .. },
            ..
        })) => {
            assert_eq!(data, b"queued chunk");
        }
        Ok(_other) => panic!("expected ToolResultChunk, got unexpected SessionCommand"),
        Err(e) => panic!("channel disconnected while waiting for chunk: {e}"),
    }
    // Only the kill can terminate the forwarder now (output_tx still alive),
    // so a successful join proves the kill was honored after the drain.
    handle.join().expect("forwarder should exit after kill");
}

#[test]
fn forwarding_thread_exits_when_output_disconnects() {
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<SessionCommand>();
    let (output_tx, output_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
    let (_kill_tx, kill_rx) = crossbeam_channel::unbounded::<()>();

    let handle = spawn_forwarding_thread(cmd_tx, 1, 1, "call_2".into(), output_rx, kill_rx);

    output_tx.send(b"last chunk".to_vec()).expect("send chunk");
    // Tool finished: dropping the output sender makes the forwarder's next
    // `recv(output_rx)` return Err (disconnect) → drain → exit.
    drop(output_tx);

    match cmd_rx.recv() {
        Ok(SessionCommand::Broadcast(DaemonMessageType::Session {
            event: SessionEvent::ToolResultChunk { data, .. },
            ..
        })) => {
            assert_eq!(data, b"last chunk");
        }
        Ok(_other) => panic!("expected ToolResultChunk, got unexpected SessionCommand"),
        Err(e) => panic!("channel disconnected while waiting for chunk: {e}"),
    }
    handle
        .join()
        .expect("forwarder should exit on output disconnect");
}

#[test]
fn forwarding_thread_exits_when_kill_sender_dropped() {
    let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded::<SessionCommand>();
    let (output_tx, output_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
    let (kill_tx, kill_rx) = crossbeam_channel::unbounded::<()>();

    let handle = spawn_forwarding_thread(cmd_tx, 1, 1, "call_3".into(), output_rx, kill_rx);

    // Dropping the kill sender disconnects kill_rx; with no output traffic
    // the select returns on the kill arm immediately and the thread exits.
    drop(kill_tx);
    handle
        .join()
        .expect("forwarder should exit when kill sender dropped");
    drop(output_tx);
}

#[test]
fn forwarding_thread_honors_kill_while_output_is_still_alive() {
    // A tool that keeps streaming keeps the output arm always-ready, which
    // would starve the biased-last kill arm if the forwarder only checked
    // the kill channel via the select.  The between-chunk kill re-check
    // must stop the thread even though the output sender is still alive
    // and has chunks queued — otherwise a busy stream would forward
    // forever after the caller stopped waiting.  Deterministic: the test
    // sends chunks and then a kill; the forwarder forwards the queued
    // burst (bounded by the queue length at kill time) and then exits,
    // never waiting on the output channel to disconnect.
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<SessionCommand>();
    let (output_tx, output_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
    let (kill_tx, kill_rx) = crossbeam_channel::unbounded::<()>();

    let handle = spawn_forwarding_thread(cmd_tx, 1, 1, "call_4".into(), output_rx, kill_rx);

    for i in 0..5 {
        output_tx
            .send(format!("chunk {i}").into_bytes())
            .expect("send chunk");
    }
    kill_tx.send(()).expect("send kill");

    // The first queued chunk is forwarded (FIFO) before the kill is
    // honored; the rest of the kill-time burst may be drained too.
    match cmd_rx.recv() {
        Ok(SessionCommand::Broadcast(DaemonMessageType::Session {
            event: SessionEvent::ToolResultChunk { data, .. },
            ..
        })) => {
            assert_eq!(data, b"chunk 0", "first queued chunk should be forwarded");
        }
        Ok(_other) => panic!("expected ToolResultChunk, got unexpected SessionCommand"),
        Err(e) => panic!("channel disconnected while waiting for chunk: {e}"),
    }
    // output_tx is still alive, so the thread can only terminate by
    // honoring the kill between chunks — a successful join proves the
    // busy-stream kill starvation is closed.
    handle
        .join()
        .expect("forwarder should exit on kill while output is still live");
    drop(output_tx);
    drop(kill_tx);
}

// -- budget resolution tests ------------------------------------------
//
// Every tool's own declaration is asserted next to that tool (the shell group,
// the image pair, `git_push`, `run_riscv`, `spawn_subsession`, and `Tool::budget`'s
// trait default). What is left here is the dispatcher's half: turning a
// declaration into an outer deadline, and attributing a call's name to the tool
// that will actually run it.

#[test]
fn outer_deadline_is_the_budget_plus_exactly_the_teardown_grace() {
    // The grace is the only difference between the tool's own ceiling and the
    // outer wait, for any budget: the wait always outlives the kill it triggers
    // by enough to drain and serialize the result.
    assert_eq!(
        outer_deadline(Some(Duration::from_secs(600))),
        Some(Duration::from_secs(600) + TOOL_TIMEOUT_GRACE),
    );
    assert_eq!(
        outer_deadline(Some(Duration::from_millis(2_500))),
        Some(Duration::from_millis(2_500) + TOOL_TIMEOUT_GRACE),
    );
    assert_eq!(
        outer_deadline(Some(Duration::ZERO)),
        Some(TOOL_TIMEOUT_GRACE),
        "an already-spent budget still leaves the teardown grace",
    );
    // A call with no budget (a sub-session's own agent loop) has no outer
    // deadline either: the wait runs unbounded rather than inventing one.
    assert_eq!(outer_deadline(None), None);
}

#[test]
fn timed_out_message_names_the_budget_not_the_outer_deadline() {
    // The number the user set is the budget, and it is what the model must read:
    // the wait's own deadline is one teardown grace larger (see the test above),
    // so reporting the deadline would tell the model a 60s tool ran for 65s while
    // the tool's own stop vocabulary said 60s.
    assert_eq!(
        timed_out_message("sh", Some(Duration::from_secs(60))),
        "tool 'sh' timed out after 1 m",
    );
    // A call that runs unbounded has no number of its own, and its wait has no
    // deadline to fire: the generic guard is the only number it could carry.
    assert_eq!(
        timed_out_message("sh", None),
        format!(
            "tool 'sh' timed out after {}",
            choreo_shared::quantity::format_duration(crate::tools::DEFAULT_TOOL_BUDGET, None)
        ),
    );
    // The rendering is NOT the deadline the wait arms: 65 is what `outer_deadline`
    // makes of a 60s budget, and it must not appear.
    let deadline = outer_deadline(Some(Duration::from_secs(60))).expect("a budget has a deadline");
    assert_eq!(deadline.as_secs(), 65);
    assert!(!timed_out_message("sh", Some(Duration::from_secs(60))).contains("65"));
}

/// A registry holding just the tools the resolution cases name: the real
/// registry's shell tools depend on what is installed on the host, and these
/// assertions must not.
fn budget_registry() -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(crate::tools::sh::Sh::for_test());
    registry.register(crate::tools::subsession::SpawnSubsession);
    registry.build()
}

#[test]
fn resolve_tool_budget_reads_the_registered_tools_declaration() {
    let registry = budget_registry();
    let session_tools = crate::mcp::ProjectToolSet::empty();

    // The declaration IS the budget: the shell group's `timeout` argument when
    // the call supplies one, the group's default when it does not.
    assert_eq!(
        resolve_tool_budget(&registry, &session_tools, "sh", r#"{"timeout": 2500}"#),
        Some(Duration::from_millis(2_500)),
    );
    assert_eq!(
        resolve_tool_budget(&registry, &session_tools, "sh", "{}"),
        Some(Duration::from_millis(
            crate::tools::SHELL_DEFAULT_TIMEOUT_MS
        )),
    );
    // A registered tool that declares no budget is an ANSWER, not a fallback:
    // the sub-session's call runs unbounded instead of getting the generic guard.
    assert_eq!(
        resolve_tool_budget(&registry, &session_tools, "spawn_subsession", "{}"),
        None,
    );
}

#[test]
fn resolve_tool_budget_defaults_for_a_name_no_tool_registered() {
    // Nothing can run such a call, but the wait still needs a number before the
    // refusal comes back: the generic guard, as it would get from any tool that
    // declared nothing.
    let registry = budget_registry();
    assert_eq!(
        resolve_tool_budget(
            &registry,
            &crate::mcp::ProjectToolSet::empty(),
            "no_such_tool",
            "{}",
        ),
        Some(crate::tools::DEFAULT_TOOL_BUDGET),
    );
}

#[test]
fn a_session_tool_shadows_the_daemon_tools_budget() {
    // A project (MCP) server wins by NAME at execution time and declares no
    // budget of its own, so a name it holds is answered with the generic guard —
    // a server that happened to expose `sh` must not inherit the shell group's
    // `timeout` argument and the (possibly huge) budget behind it.
    let registry = budget_registry();
    let session_tools = crate::mcp::ProjectToolSet::new(
        vec![Box::new(crate::tools::sh::Sh::for_test()) as Box<dyn crate::tools::ToolDyn>],
        HashSet::new(),
    );
    assert!(
        session_tools.has("sh"),
        "the session set must hold the shadowing tool",
    );

    // Same name, same arguments; only the set differs. A daemon shell tool would
    // honour this request with 30 minutes.
    let args = r#"{"timeout": 1800000}"#;
    assert_eq!(
        resolve_tool_budget(&registry, &session_tools, "sh", args),
        Some(crate::tools::DEFAULT_TOOL_BUDGET),
        "a session tool must not inherit the daemon tool's budget",
    );
    // Without the set, the daemon tool's own declaration is used — so the test
    // above is about the shadowing, not about the request being ignored.
    assert_eq!(
        resolve_tool_budget(&registry, &crate::mcp::ProjectToolSet::empty(), "sh", args),
        Some(Duration::from_mins(30)),
    );
}

// -- spawn_single_tool tests ---------------------------------------

#[test]
fn spawn_single_tool_fast_returns_result() {
    let handle = run_spawn_single_tool(
        FastTestTool,
        "_test_fast",
        "{}",
        Some(Duration::from_secs(60)),
    );
    assert!(
        !handle.output.is_error,
        "expected success: {}",
        handle.output.content
    );
    assert!(
        handle.output.content.contains("fast result"),
        "{}",
        handle.output.content
    );
    assert!(handle.image.is_none(), "expected no image from fast tool");
}

#[test]
fn spawn_single_tool_no_timeout_still_completes() {
    let handle = run_spawn_single_tool(FastTestTool, "_test_fast", "{}", None);
    assert!(
        !handle.output.is_error,
        "expected success: {}",
        handle.output.content
    );
    assert!(
        handle.output.content.contains("fast result"),
        "{}",
        handle.output.content
    );
}

#[test]
fn concurrent_tools_deliver_in_completion_order() {
    // Tool A (dispatched first) blocks until released; tool B (dispatched
    // second) completes immediately. B must arrive through the shared
    // batch channel before A — a fast tool is no longer gated by the
    // slowest tool the model listed before it.
    let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
    let (ctx, cmd_tx) = spawn_test_ctx();
    // Each dispatched call owns its own context and cancel signal, so the
    // second call gets a fresh pair rather than a clone of the first's (the
    // type is deliberately not `Clone` — see `ToolContextSeed::for_call`).
    let (_fast_signal, fast_cancel) = crate::tools::cancel::cancel_pair();
    let fast_ctx = ToolContext::new(ctx.session_id, Arc::clone(&ctx.db), ctx.daemon_tx.clone());
    let (_slow_signal, slow_cancel) = crate::tools::cancel::cancel_pair();

    let mut registry = ToolRegistry::new();
    registry.register(BlockingTestTool {
        proceed: std::sync::Mutex::new(Some(proceed_rx)),
    });
    registry.register(FastTestTool);
    let registry = registry.build();

    let slow_call = ChatToolCall {
        id: "call_slow".into(),
        name: "_test_blocking".into(),
        arguments_json: "{}".into(),
        caller: None,
    };
    let fast_call = ChatToolCall {
        id: "call_fast".into(),
        name: "_test_fast".into(),
        arguments_json: "{}".into(),
        caller: None,
    };

    let (batch_tx, batch_rx) = crossbeam_channel::unbounded::<ToolHandle>();

    // Dispatch the slow tool first, then the fast one.  The slow tool's
    // 5s timeout is a deadlock guard only: in the correct implementation
    // the fast result arrives immediately and the slow tool is released
    // well before its deadline, so the blocking `recv`s below never wait
    // on a timer — they are deterministic (AGENTS.md forbids time-based
    // waits in unit tests).  If a regression made the collector wait in
    // dispatch order, the slow tool would hit its timeout instead and
    // the name assertion below would fail the test rather than hang it.
    // The kill senders are held for the drain's lifetime — dropping them
    // would disconnect the kill channels and stop the wait-loops early.
    // Each call's `budget` repeats the number its wait is armed with: no
    // deadline arm can fire here, so the two need no teardown grace between
    // them.
    let _slow_kill = spawn_single_tool(SpawnToolArgs {
        tool_call: slow_call,
        budget: Some(Duration::from_secs(5)),
        timeout: Some(Duration::from_secs(5)),
        stream_id: 1,
        session_id: 1,
        registry: Arc::clone(&registry),
        session_tools: Arc::new(crate::mcp::ProjectToolSet::empty()),
        cmd_tx: cmd_tx.clone(),
        x_credentials: None,
        working_dir: None,
        ctx,
        cancel: slow_cancel,
        invocation_description: String::new(),
        started_at: Instant::now(),
        result_tx: batch_tx.clone(),
    });
    let _fast_kill = spawn_single_tool(SpawnToolArgs {
        tool_call: fast_call,
        budget: Some(Duration::from_secs(60)),
        timeout: Some(Duration::from_secs(60)),
        stream_id: 1,
        session_id: 1,
        registry,
        session_tools: Arc::new(crate::mcp::ProjectToolSet::empty()),
        cmd_tx,
        x_credentials: None,
        working_dir: None,
        ctx: fast_ctx,
        cancel: fast_cancel,
        invocation_description: String::new(),
        started_at: Instant::now(),
        result_tx: batch_tx,
    });

    // The fast tool must arrive first despite being dispatched second.
    let first = batch_rx.recv().expect("expected a first tool result");
    assert_eq!(first.tool_call.name, "_test_fast");
    assert!(
        first.output.content.contains("fast result"),
        "{}",
        first.output.content
    );

    // Release the slow tool; its result arrives second.
    drop(proceed_tx);
    let second = batch_rx.recv().expect("expected the slow tool result");
    assert_eq!(second.tool_call.name, "_test_blocking");
    assert!(
        second.output.content.contains("blocked tool done"),
        "{}",
        second.output.content
    );
}

#[test]
fn wait_loop_honors_kill_while_tool_is_still_running() {
    // A tool that blocks until released; a collector kill must stop the
    // wait-loop (forwarder + cooperative flag) and deliver a "cancelled"
    // result immediately, without waiting for the tool to finish — even
    // with NO timeout, where the wait-loop would otherwise block on the
    // tool's result channel forever.
    let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
    let (ctx, cmd_tx) = spawn_test_ctx();
    let (_cancel_signal, cancel) = crate::tools::cancel::cancel_pair();
    let cancel_flag = Arc::clone(&ctx.cancelled);

    let mut registry = ToolRegistry::new();
    registry.register(BlockingTestTool {
        proceed: std::sync::Mutex::new(Some(proceed_rx)),
    });
    let registry = registry.build();

    let tool_call = ChatToolCall {
        id: "call_kill".into(),
        name: "_test_blocking".into(),
        arguments_json: "{}".into(),
        caller: None,
    };

    let (result_tx, result_rx) = crossbeam_channel::unbounded::<ToolHandle>();
    let kill_tx = spawn_single_tool(SpawnToolArgs {
        tool_call,
        budget: None,
        timeout: None, // unbounded — the kill is the only wakeup
        stream_id: 1,
        session_id: 1,
        registry,
        session_tools: Arc::new(crate::mcp::ProjectToolSet::empty()),
        cmd_tx,
        x_credentials: None,
        working_dir: None,
        ctx,
        cancel,
        invocation_description: String::new(),
        started_at: Instant::now(),
        result_tx,
    });

    // The tool is blocked inside execute_streaming_json; the kill must
    // reach the wait-loop and produce a cancelled result without the tool
    // finishing.  Deterministic: `recv` blocks until the cancelled handle
    // arrives, and the wait-loop sends it only after setting the flag.
    kill_tx.send(()).expect("send kill");

    let handle = result_rx
        .recv()
        .expect("cancelled result must be delivered");
    assert!(handle.output.is_error, "{}", handle.output.content);
    assert!(
        handle.output.content.contains("cancelled"),
        "{}",
        handle.output.content
    );
    // The cooperative flag must be set so the tool itself can stop early.
    assert!(
        cancel_flag.load(Ordering::Relaxed),
        "cooperative cancel flag must be set"
    );

    // Release the still-blocked tool so its execution thread exits.
    drop(proceed_tx);
}

// -- the wait loops fire the call's cancel signal ---------------------
//
// The dispatcher is the only sender of a call's cancel signal, so these drive
// `spawn_single_tool` end to end with a tool that waits on ITS OWN call's signal:
// only the arm under test can wake it. Deterministic — the tool is blocked
// before any arm can fire, so no arm wins by timing, and the bounded receive
// below exists only so a broken implementation fails instead of hanging.

/// The per-call setup that call after call can share: the session store, its
/// senders, the temp dir backing the database, and the tool registry (which
/// holds the one [`CancelWatchingTool`] every call names, reporting each wakeup
/// on a channel the loop drains once per call). `ToolContext` itself is per call
/// — its cancel signal is deliberately not cloneable, and its cooperative flag
/// is per call too — so only the parts that outlive a call live here. Hoisting
/// them is what makes a high-iteration regression loop cheap: a fresh temp dir,
/// `redb` database and tool registry per dispatch cost milliseconds, while the
/// dispatch itself costs microseconds.
struct CancelCallFixture {
    db: Arc<Store>,
    daemon_tx: crossbeam_channel::Sender<DaemonCommand>,
    cmd_tx: crossbeam_channel::Sender<SessionCommand>,
    session_tools: Arc<crate::mcp::ProjectToolSet>,
    /// Built once for every call: the registered tool object is stateless apart
    /// from its wakeup sender, and the calls this fixture dispatches are
    /// sequential, so one registry serves them all.
    registry: Arc<ToolRegistry>,
    /// The tool's wakeup report — exactly one message per call, consumed before
    /// the next call is dispatched.
    woke_rx: crossbeam_channel::Receiver<()>,
    /// Held so the store's database file outlives every call made from it.
    _dir: tempfile::TempDir,
}

impl CancelCallFixture {
    fn new() -> Self {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded::<SessionCommand>();
        let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded::<DaemonCommand>();
        drop(daemon_rx);
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).expect("Database"),
        ));
        let (woke_tx, woke_rx) = crossbeam_channel::unbounded::<()>();
        let mut registry = ToolRegistry::new();
        registry.register(CancelWatchingTool { woke: woke_tx });
        Self {
            db,
            daemon_tx,
            cmd_tx,
            session_tools: Arc::new(crate::mcp::ProjectToolSet::empty()),
            registry: registry.build(),
            woke_rx,
            _dir: dir,
        }
    }

    /// Dispatch one `CancelWatchingTool` call and return the batch receiver,
    /// the signal's observation handles, and the collector's kill sender
    /// (dropping it would stop the wait loop, so the caller holds it).
    ///
    /// `timeout` is the deadline the wait arms; `budget` is the call's own
    /// number, which only a synthesized timeout message reads. The fixture's
    /// tool arms nothing from either — it reads its cancel signal alone — so
    /// the two are free to differ, which is what lets the deadline test tell a
    /// message naming the budget from one naming the deadline.
    fn dispatch(
        &self,
        timeout: Option<Duration>,
        budget: Option<Duration>,
    ) -> (
        crossbeam_channel::Receiver<ToolHandle>,
        crossbeam_channel::Receiver<()>,
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    ) {
        // A fresh pair per call: one signal belongs to exactly one call, and its
        // cooperative flag lives on the per-call context.
        let (signal, handle) = crate::tools::cancel::cancel_pair();
        let probe = signal.receiver().clone();
        let mut ctx = ToolContext::new(1, Arc::clone(&self.db), self.daemon_tx.clone());
        ctx.cancel = Some(signal);

        let (result_tx, result_rx) = crossbeam_channel::unbounded::<ToolHandle>();
        let kill_tx = spawn_single_tool(SpawnToolArgs {
            tool_call: ChatToolCall {
                id: "call_cancel".into(),
                name: "_test_cancel_watch".into(),
                arguments_json: "{}".into(),
                caller: None,
            },
            budget,
            timeout,
            stream_id: 1,
            session_id: 1,
            registry: Arc::clone(&self.registry),
            session_tools: Arc::clone(&self.session_tools),
            cmd_tx: self.cmd_tx.clone(),
            x_credentials: None,
            working_dir: None,
            ctx,
            cancel: handle,
            invocation_description: String::new(),
            started_at: Instant::now(),
            result_tx,
        });
        // One message per call, and the calls are sequential, so a clone is the
        // iteration's own view of the wakeup rather than a second consumer.
        (result_rx, self.woke_rx.clone(), kill_tx, probe)
    }
}

/// Dispatch a single `CancelWatchingTool` call: the one-shot shape of
/// [`CancelCallFixture::dispatch`], for tests that make only one call.
fn spawn_cancel_watcher(
    timeout: Option<Duration>,
) -> (
    crossbeam_channel::Receiver<ToolHandle>,
    crossbeam_channel::Receiver<()>,
    crossbeam_channel::Sender<()>,
    crossbeam_channel::Receiver<()>,
) {
    CancelCallFixture::new().dispatch(timeout, None)
}

/// The wait this test mirrors is bounded by a *event*, not by a clock: the tool
/// only reports after the signal woke it, so a broken implementation fails the
/// assertion rather than passing late.
const CANCEL_WAKE_DEADLINE: Duration = Duration::from_secs(10);

#[test]
fn kill_arm_fires_the_calls_cancel_signal() {
    // A collector kill stops the WAIT, which on its own leaves a subprocess
    // tool blocked in its own wait until its budget expires. Firing the call's
    // signal is what actually stops the child, so the tool must wake from the
    // signal itself — not from the cooperative flag, which it never reads.
    let (result_rx, woke_rx, kill_tx, _probe) = spawn_cancel_watcher(None);

    kill_tx.send(()).expect("send the collector kill");

    let handle = result_rx
        .recv()
        .expect("the killed call must still deliver a handle");
    assert!(handle.output.is_error, "{}", handle.output.content);
    assert!(
        handle.output.content.contains("cancelled"),
        "{}",
        handle.output.content
    );
    woke_rx
        .recv_timeout(CANCEL_WAKE_DEADLINE)
        .expect("the kill arm must fire the call's cancel signal");
}

#[test]
fn deadline_arm_fires_the_calls_cancel_signal() {
    // An overrun tool must stop, not merely be reported as timed out: the
    // deadline arm fires the signal exactly as the kill arm does. A zero outer
    // deadline makes the exact timer immediately ready in the biased fast path,
    // so no time passes.
    //
    // The call's own budget is a separate, non-zero number, and that is what pins
    // the delivered message to the budget field: an arm naming the deadline it
    // armed could only report the zero, while the message must carry the number
    // the user set.
    //
    // The dispatch repeats because ONE iteration cannot see the defect this test
    // guards. The deadline arm must drain the result channel BEFORE it fires the
    // call's signal: the tool below is woken by that very signal, so an arm that
    // sent first would let it return into the middle of the drain, where the
    // result is honoured as "a result that queued in the same instant" — a
    // call that genuinely overran its budget recorded with the tool's own
    // return value. Draining first makes a single iteration deterministic (the
    // tool cannot produce a result before a signal that is only sent afterwards),
    // so the repetition is not covering nondeterminism in the fixed code; it is
    // insurance against a future regression that restores the wrong order.
    //
    // The loop's size comes from measurement. With the send placed before the
    // drain, a single dispatch was measured to produce "cancel observed" (the
    // tool's own return) about once in 535 dispatches on a quiet machine (23
    // failures across 25 1000-iteration runs, so a maximum-likelihood estimate of
    // 1 in 535; under CPU oversubscription the same defect was seen about 1 in
    // 128, i.e. load only makes it easier to catch). The batch below therefore
    // runs 4000 dispatches, at which (534/535)^4000 ≈ 0.06% of runs would miss
    // such a regression, while at the 1-in-60 rate the same defect has been
    // measured at the miss probability is about 1e-29. That estimate was checked
    // the only way it can be: with the wrong order restored, 20 of 20 runs of
    // this loop caught it (the first failing round ranged from 0 to 128 of 500).
    //
    // The dispatches run in batches rather than one at a time: each call owns its
    // own signal, wait loop and context, so a batch is independent — and running
    // several at once is the dispatcher's real shape (its concurrent path runs a
    // batch in parallel). It is also what keeps the loop affordable, since the
    // cost of a dispatch is dominated by the three threads it spawns and those
    // overlap within a batch: 4000 dispatches take ~0.3 s, versus ~0.14 ms each
    // run one at a time.
    let fixture = CancelCallFixture::new();
    // What the delivered message must say to prove it named the budget: these
    // calls are armed with a ZERO deadline, so no message that reported the
    // deadline could carry this number.
    let budget_message = format!(
        "timed out after {}",
        choreo_shared::quantity::format_duration(DEADLINE_TEST_BUDGET, None)
    );
    for round in 0..DEADLINE_REGRESSION_ROUNDS {
        let calls: Vec<_> = (0..DEADLINE_REGRESSION_BATCH)
            .map(|_| fixture.dispatch(Some(Duration::ZERO), Some(DEADLINE_TEST_BUDGET)))
            .collect();
        for (result_rx, woke_rx, _kill_tx, _probe) in calls {
            let handle = result_rx
                .recv()
                .expect("the timed-out call must still deliver a handle");
            assert!(
                handle.output.is_error,
                "round {round}: a timed-out call must not report success: {}",
                handle.output.content
            );
            assert!(
                handle.output.content.contains(&budget_message),
                "round {round}: the message must name the call's budget, not the deadline: {}",
                handle.output.content
            );
            woke_rx
                .recv_timeout(CANCEL_WAKE_DEADLINE)
                .expect("the deadline arm must fire the call's cancel signal");
        }
    }
}

/// How many batches of timed-out dispatches
/// [`deadline_arm_fires_the_calls_cancel_signal`] runs, and how many calls each
/// batch holds; see that test for the measurement behind the numbers.
const DEADLINE_REGRESSION_ROUNDS: usize = 500;
const DEADLINE_REGRESSION_BATCH: usize = 8;

/// The budget [`deadline_arm_fires_the_calls_cancel_signal`] dispatches under —
/// deliberately far from the zero deadline that makes its timer fire, so the
/// delivered message can name this number only by reading the call's budget.
const DEADLINE_TEST_BUDGET: Duration = Duration::from_secs(2);

/// The per-call setup [`serial_deadline_arm_records_a_timeout_not_the_tools_return`]
/// can reuse for every call: the store, the [`RequestContext`] the serial wait
/// reads, and the registry holding the one [`CancelWatchingTool`] each call names
/// (plus the wakeup channel its calls report on). The `ToolContext` a tool
/// receives is deliberately NOT here — [`execute_tool_with_timeout`] builds one
/// per call because a call's cancel signal is not cloneable and belongs to
/// exactly one call — so only what outlives a call lives in the fixture.
///
/// Hoisting this is what makes a high-iteration regression loop affordable: a
/// fresh temp dir and `redb` database per call cost milliseconds, while the call
/// itself costs microseconds.
struct SerialCallFixture {
    /// Shared across calls: the serial wait only reads it (loading the registry
    /// snapshot and cloning the command sender).
    request_ctx: RequestContext,
    session_tools: Arc<crate::mcp::ProjectToolSet>,
    /// A clone of the request-level cancellation channel, handed to each call.
    /// The sender lives in this fixture so the channel is never disconnected —
    /// a disconnected receiver is immediately ready, which would select the
    /// cancel arm instead of the deadline arm under test.
    cancel_rx: crossbeam_channel::Receiver<()>,
    /// The tool's wakeup report — exactly one message per call, drained before
    /// the next call starts.
    woke_rx: crossbeam_channel::Receiver<()>,
    /// Held for the fixture's lifetime (see `cancel_rx`).
    _cancel_tx: crossbeam_channel::Sender<()>,
    /// Held so the store's database file outlives every call made from it.
    _dir: tempfile::TempDir,
}

impl SerialCallFixture {
    fn new() -> Self {
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded::<SessionCommand>();
        let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded::<DaemonCommand>();
        drop(daemon_rx);
        let (cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).expect("Database"),
        ));
        let (woke_tx, woke_rx) = crossbeam_channel::unbounded::<()>();
        let mut registry = ToolRegistry::new();
        registry.register(CancelWatchingTool { woke: woke_tx });
        let request_ctx = RequestContext {
            cmd_tx,
            session_id: 1,
            db,
            tool_registry: registry.build().into_shared(),
            daemon_tx,
            max_turns: 0,
            lag_limits: crate::broadcast::LagLimits::default(),
            global_lag: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            substrate_credential: None,
            warm_policy: crate::cache_warm::WarmPolicy::default(),
        };
        Self {
            request_ctx,
            session_tools: Arc::new(crate::mcp::ProjectToolSet::empty()),
            cancel_rx,
            woke_rx,
            _cancel_tx: cancel_tx,
            _dir: dir,
        }
    }

    /// Run one `CancelWatchingTool` call through the SERIAL wait under
    /// `timeout_dur` and return the wait's `(output, cancelled)` pair plus a
    /// handle on the shared wakeup channel the call's tool reports on (one
    /// message per call, whichever thread reads it).
    fn call(&self, timeout_dur: Duration) -> (ToolOutput, bool, crossbeam_channel::Receiver<()>) {
        let tool_call = ChatToolCall {
            id: "call_serial".into(),
            name: "_test_cancel_watch".into(),
            arguments_json: "{}".into(),
            caller: None,
        };
        // One number for both halves of the wait, matching `run_exec_tool`: the
        // test tool arms no child from its budget, so budget and deadline are
        // deliberately equal here.
        let mut session = SessionState::empty();
        let (output, cancelled, _image) = execute_tool_with_timeout(ExecuteToolParams {
            tool_call: &tool_call,
            x_credentials: None,
            working_dir: None,
            budget: Some(timeout_dur),
            timeout_dur,
            stream_id: 1,
            session_id: 1,
            session: &mut session,
            session_tools: Arc::clone(&self.session_tools),
            cancel_rx: &self.cancel_rx,
            ctx: &self.request_ctx,
            invocation_description: "test invocation",
        });
        (output, cancelled, self.woke_rx.clone())
    }
}

#[test]
fn serial_deadline_arm_records_a_timeout_not_the_tools_return() {
    // The SERIAL wait's deadline arm must drain the tool's result channel BEFORE
    // it fires the call's cancel signal. The tool every call here names is
    // blocked in a wait on that very signal, so an arm that sent first would let
    // it return into the middle of the drain, where the result is honoured as "a
    // result that queued in the same instant" — a call that genuinely overran
    // its budget recorded with the tool's own return value ("cancel observed",
    // not an error) instead of its timeout. `execute_tool_timeout` cannot catch
    // that: its blocking tool ignores the signal, so it passes under either
    // ordering.
    //
    // A zero timeout makes the exact timer immediately ready in the biased fast
    // path (the `at` flavour's `try_recv` compares `Instant::now()` against the
    // delivery time), so the deadline arm fires without any time-based wait — no
    // sleeps in unit tests (AGENTS.md).
    //
    // ONE call is deterministic with the drain first: the tool cannot produce a
    // result before a signal that is only sent afterwards, so a single iteration
    // passes every time. The repetition is therefore not covering nondeterminism
    // in the correct code — it is insurance against a regression that restores
    // the wrong order, which only shows up when the woken tool's return value
    // lands inside the drain's window.
    //
    // The size comes from measurement. With the send placed before the drain, a
    // single serial call produced the tool's return about 1.2e-4 of the time (59
    // failures across 480 000 calls, over six runs of 80 000, i.e. roughly 1 in
    // 8 100; the drain is a `try_recv` within a microsecond of the send, while
    // the woken tool still has to be scheduled, run the registry dispatch and
    // send its result — so the defect is rarer here than on the concurrent path,
    // whose wait-loop threads compete with a whole batch). At 4 800 calls that
    // predicts (1 - 1.2e-4)^4800 ≈ 56% of runs missing such a regression, and it
    // was checked the only way it can be: with the wrong order restored, 21 of
    // 38 runs of this test caught it. About half is the honest figure for a test
    // this cheap — a rate to raise rather than a reason to pretend otherwise.
    //
    // Calls run on several threads rather than one at a time for exactly that
    // reason: a call costs ~27µs marginal with eight in flight against ~71µs run
    // alone (each call spawns two threads and wakes one), so the same wall time
    // buys 2.5× the calls and 2.5× the chance of catching the defect. 4 800 calls
    // measure 0.21–0.26 s in isolation, ~0.05 s of which is the fixture and
    // process setup — what this suite can spare. Independent threads are sound
    // here because a call owns its own signal, context, wait and tool object;
    // nothing is shared between them but the fixture.
    let fixture = SerialCallFixture::new();
    std::thread::scope(|scope| {
        for _ in 0..SERIAL_DEADLINE_REGRESSION_THREADS {
            let fixture = &fixture;
            // A panic in any thread propagates out of the scope, so the
            // assertions stay next to the call that produced the data.
            scope.spawn(move || {
                for call in 0..SERIAL_DEADLINE_REGRESSION_CALLS {
                    let (output, cancelled, woke_rx) = fixture.call(Duration::ZERO);
                    assert!(
                        output.is_error,
                        "call {call}: a timed-out call must not report success: {}",
                        output.content
                    );
                    assert!(
                        output.content.contains("timed out"),
                        "call {call}: the wait must report its timeout, not the tool's return: {}",
                        output.content
                    );
                    // A timeout is not a request cancellation: nothing consumed
                    // the request-level cancel channel, so the caller keeps the
                    // request going (only the call itself was stopped).
                    assert!(
                        !cancelled,
                        "call {call}: a timeout must not report a cancellation"
                    );
                    // The arm must still fire the call's signal — that is what
                    // stops a subprocess the tool spawned. Waiting for a wakeup
                    // per call also keeps blocked tools from stacking up, since
                    // the fixture's tool reports on one channel all the threads
                    // draw from (one message per call, so the counts balance).
                    woke_rx
                        .recv_timeout(CANCEL_WAKE_DEADLINE)
                        .expect("the serial deadline arm must fire the call's cancel signal");
                }
            });
        }
    });
}

/// How many threads [`serial_deadline_arm_records_a_timeout_not_the_tools_return`]
/// drives and how many serial calls each makes; see that test for the
/// measurement behind the numbers.
const SERIAL_DEADLINE_REGRESSION_THREADS: usize = 8;
const SERIAL_DEADLINE_REGRESSION_CALLS: usize = 600;

#[test]
fn a_finished_call_fires_no_cancel() {
    // The completion arm must never fire the signal: a tool that produced a
    // real result keeps it, and a signal that fired for a finished call would
    // make the result look cancelled to everything downstream. The probe is a
    // clone of the call's receiver, read after the handle arrived, so it
    // observes the whole life of the channel.
    let CancelCtx {
        ctx,
        handle,
        probe,
        cmd_tx,
    } = spawn_test_ctx_with_cancel();

    let mut registry = ToolRegistry::new();
    registry.register(FastTestTool);
    let registry = registry.build();

    let (result_tx, result_rx) = crossbeam_channel::unbounded::<ToolHandle>();
    // Held for the call's lifetime: dropping the kill sender would stop the
    // wait-loop through the disconnect path instead of the completion path.
    let _kill_tx = spawn_single_tool(SpawnToolArgs {
        tool_call: ChatToolCall {
            id: "call_fast".into(),
            name: "_test_fast".into(),
            arguments_json: "{}".into(),
            caller: None,
        },
        // No timer and no budget of its own (the fast tool declares none, and
        // it finishes): only the completion arm can end this wait.
        budget: None,
        timeout: None,
        stream_id: 1,
        session_id: 1,
        registry,
        session_tools: Arc::new(crate::mcp::ProjectToolSet::empty()),
        cmd_tx,
        x_credentials: None,
        working_dir: None,
        ctx,
        cancel: handle,
        invocation_description: String::new(),
        started_at: Instant::now(),
        result_tx,
    });

    let delivered = result_rx.recv().expect("the fast tool must deliver");
    assert!(!delivered.output.is_error, "{}", delivered.output.content);
    assert!(
        delivered.output.content.contains("fast result"),
        "{}",
        delivered.output.content
    );
    assert_ne!(
        probe.try_recv(),
        Ok(()),
        "a finished call must not fire the call's cancel signal"
    );
}

// -- missing_calls tests ------------------------------------------------

#[test]
fn missing_calls_skips_delivered_by_id_not_index() {
    // A (slow, dies before delivering), B (fast, delivered), C (slow,
    // dies): handles arrive in completion order, so B is delivered first
    // and received == 1.  Skipping the first 1 entry by *index* would
    // mark A delivered and synthesize C in its place — misattributing the
    // panic to the wrong tool.  Filtering by call_id must synthesize A
    // and C (in dispatch order), never B.
    let call_infos = vec![
        CallInfo {
            call_id: "a".into(),
            tool_name: "slow_1".into(),
            arguments_json: "{}".into(),
            invocation_description: "a".into(),
            started_at: Instant::now(),
            // Never sent to — the kill channel is irrelevant to the
            // missing-call filter under test.
            kill_tx: crossbeam_channel::unbounded().0,
        },
        CallInfo {
            call_id: "b".into(),
            tool_name: "fast".into(),
            arguments_json: "{}".into(),
            invocation_description: "b".into(),
            started_at: Instant::now(),
            kill_tx: crossbeam_channel::unbounded().0,
        },
        CallInfo {
            call_id: "c".into(),
            tool_name: "slow_2".into(),
            arguments_json: "{}".into(),
            invocation_description: "c".into(),
            started_at: Instant::now(),
            kill_tx: crossbeam_channel::unbounded().0,
        },
    ];
    let delivered = HashSet::from(["b".to_string()]);
    let missing: Vec<&str> = missing_calls(&call_infos, &delivered)
        .map(|info| info.call_id.as_str())
        .collect();
    assert_eq!(missing, vec!["a", "c"]);
}

#[test]
fn missing_calls_empty_when_all_delivered() {
    let call_infos = vec![CallInfo {
        call_id: "a".into(),
        tool_name: "read_file".into(),
        arguments_json: "{}".into(),
        invocation_description: "a".into(),
        started_at: Instant::now(),
        // Never sent to — the kill channel is irrelevant to the
        // missing-call filter under test.
        kill_tx: crossbeam_channel::unbounded().0,
    }];
    let delivered = HashSet::from(["a".to_string()]);
    assert_eq!(missing_calls(&call_infos, &delivered).count(), 0);
}

// -- extract_json_string tests ------------------------------------------
