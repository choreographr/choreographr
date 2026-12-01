use super::{
    STREAMING_CHANNEL_CAPACITY, Tool, ToolExecError, ToolOutputFormat, ToolRegistry,
    context::ToolContext, finish_tool_output, run::cancelled_message,
};
use choreo_ai_protocols::ChatToolCall;
use choreo_keystore::ServiceCredential;
use crossbeam_channel;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Weak;
use std::thread;
use tracing::debug;

pub(crate) struct RunSeries {
    registry: Weak<ToolRegistry>,
}

impl RunSeries {
    pub fn new(registry: Weak<ToolRegistry>) -> Self {
        RunSeries { registry }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SeriesStep {
    /// Name of the tool to call.
    tool: String,
    /// Arguments for the tool. Use {{`step_1`}}, {{`step_2`}}, etc. nested in
    /// string values to reference the output of a previous step (1-based).
    arguments: serde_json::Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct RunSeriesInput {
    /// Ordered list of tool calls to execute sequentially.
    steps: Vec<SeriesStep>,
}

impl Tool for RunSeries {
    type Args = RunSeriesInput;
    type Return = String;
    type Error = ToolExecError;

    fn name(&self) -> &'static str {
        "run_series"
    }

    fn group(&self) -> &'static str {
        "core"
    }

    fn description(&self) -> &'static str {
        "Execute a sequence of tool calls one at a time in order. \
         Each step runs only after the previous step succeeds. \
         If any step returns an error, the series stops immediately. \
         Use {{step_1}}, {{step_2}}, ... in step arguments to reference \
         the output of a previous step ({{step_1}} refers to the first step's output, etc.). \
         Note: placeholders found inside previous step outputs are NOT substituted \
         to avoid double-substitution — only literal {{step_N}} patterns in the \
         original arguments are resolved."
    }

    fn supports_streaming_output() -> bool {
        true
    }

    fn describe_invocation(&self, args: &Self::Args) -> String {
        let registry = self.registry.upgrade();
        let mut parts = vec![format!(
            "Running a series of {} tool call(s):",
            args.steps.len()
        )];
        for (i, step) in args.steps.iter().enumerate() {
            let step_args_json = serde_json::to_string(&step.arguments).unwrap_or_default();
            let desc = registry
                .as_ref()
                .and_then(|r| r.describe_invocation_for(&step.tool, &step_args_json))
                .unwrap_or_else(|| format!("Step {}.", i + 1));
            parts.push(format!("{}. {}", i + 1, desc));
        }
        parts.join("\n")
    }

    fn return_string(ret: &Self::Return) -> String {
        ret.clone()
    }

    fn execute(
        &self,
        args: Self::Args,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        execute_series(
            &self.registry,
            &args.steps,
            x_credentials,
            working_dir,
            ctx,
            None,
        )
    }

    fn execute_streaming(
        &self,
        args: Self::Args,
        x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        output_tx: crossbeam_channel::Sender<Vec<u8>>,
        ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        execute_series(
            &self.registry,
            &args.steps,
            x_credentials,
            working_dir,
            ctx,
            Some(&output_tx),
        )
    }
}

/// Walk the JSON value tree and replace `{{step_N}}` placeholders in string
/// values with the corresponding step output (1-based index).
///
/// Uses a single-pass scan so that substituted content is never re-scanned
/// for further placeholders — preventing double-substitution when a step's
/// output happens to contain text that looks like a placeholder.
fn substitute_args(args: &Value, outputs: &HashMap<usize, String>) -> Value {
    match args {
        Value::String(s) => {
            let mut result = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(start) = rest.find("{{step_") {
                // Push everything before the placeholder. All indices below
                // derive from `find` (char boundaries); the get() fallbacks
                // preserve exact behavior if a boundary were ever invalid.
                result.push_str(rest.get(..start).unwrap_or(""));
                rest = rest.get(start + 7..).unwrap_or(""); // advance past "{{step_"

                // Find the closing "}}" to extract the index.
                if let Some(end) = rest.find("}}") {
                    if let Ok(idx) = rest.get(..end).unwrap_or("").parse::<usize>() {
                        if let Some(output) = outputs.get(&idx) {
                            result.push_str(output);
                        } else {
                            // Unknown step index — emit the placeholder as-is.
                            let _ = write!(result, "{{{{step_{idx}}}}}");
                        }
                    } else {
                        // Non-numeric index — emit the full placeholder as-is.
                        let _ = write!(result, "{{{{step_{}}}}}", rest.get(..end).unwrap_or(""));
                    }
                    rest = rest.get(end + 2..).unwrap_or(""); // advance past "}}"
                } else {
                    // No closing "}}" — emit the trailing "{{step_" and stop.
                    result.push_str("{{step_");
                    result.push_str(rest);
                    rest = "";
                    break;
                }
            }
            result.push_str(rest);
            Value::String(result)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_args(v, outputs)))
                .collect(),
        ),
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| substitute_args(v, outputs)).collect())
        }
        other => other.clone(),
    }
}

/// Shared execution core for both `execute` and `execute_streaming`.
///
/// Iterates over steps sequentially. After each step checks
/// `ToolOutput.is_error` — on failure the series
/// stops immediately and propagates the error.
///
/// A cancelled call stops the series before its next step: every iteration
/// begins by asking whether the call is cancelled and returns the shared
/// `cancelled_message("run_series")` when it is, so a cancel that lands
/// mid-series costs at most the step already in flight. That step is not
/// interrupted — a latch answers questions and cannot wake a wait — so its real
/// result is reported rather than relabelled as a cancel.
fn execute_series(
    registry: &Weak<ToolRegistry>,
    steps: &[SeriesStep],
    x_credentials: Option<&ServiceCredential>,
    working_dir: Option<&Path>,
    ctx: Option<&ToolContext>,
    output_tx: Option<&crossbeam_channel::Sender<Vec<u8>>>,
) -> Result<String, ToolExecError> {
    let registry = registry
        .upgrade()
        .ok_or_else(|| ToolExecError("ToolRegistry no longer available".to_string()))?;

    if steps.is_empty() {
        return Ok("{}".to_string());
    }

    // Maps 1-based step index → raw output content from ToolResult.
    let mut step_outputs: HashMap<usize, String> = HashMap::new();

    for (i, step) in steps.iter().enumerate() {
        let step_idx = i + 1;

        // Before this step does any work, ask whether the call is over. The
        // latch — not the wakeup — is what answers: a call's cancel signal is a
        // one-message queue, and whichever step was waiting when the cancel
        // fired consumed that message, so a later step would find an empty queue
        // on a call the dispatcher has already reported as cancelled. The latch
        // stays set for the call's whole life, so it is the only thing that can
        // tell this step to stay unstarted.
        //
        // The gate sits ahead of the substitution and the relay spawn so a
        // cancelled series does no work at all for the steps it will never run.
        // There is deliberately no matching check after the dispatch: a step
        // already running when the cancel lands is not interrupted (a latch
        // cannot wake a wait), so it keeps its real result instead of having a
        // completed step reported as a cancel.
        if ctx.is_some_and(ToolContext::is_cancelled) {
            debug!(
                step = step_idx,
                "stopping a cancelled tool call before its next series step"
            );
            return Err(ToolExecError(cancelled_message("run_series")));
        }

        // Substitute {{step_N}} placeholders with prior step outputs.
        let substituted_args = substitute_args(&step.arguments, &step_outputs);
        let args_json = serde_json::to_string(&substituted_args).map_err(|e| {
            ToolExecError(format!(
                "failed to serialize step {step_idx} arguments: {e}"
            ))
        })?;

        let tool_call = ChatToolCall {
            id: format!("run_series/step_{step_idx}"),
            name: step.tool.clone(),
            arguments_json: args_json,
            caller: None,
        };

        // Pipe sub-tool streaming output through the relay thread to the
        // parent output channel so subscribers see output in real-time.
        let output = if let Some(parent_tx) = output_tx.as_ref() {
            // Bounded like the parent streaming channel (see
            // `STREAMING_CHANNEL_CAPACITY`): a sub-tool that out-produces the
            // relay — which in turn blocks on the bounded parent channel —
            // applies backpressure instead of buffering unboundedly in
            // memory.  The relay drains continuously, so this cannot
            // deadlock; if the parent channel is gone the relay exits and
            // drops the receiver, failing any blocked `send`.
            let (sub_tx, sub_rx) =
                crossbeam_channel::bounded::<Vec<u8>>(STREAMING_CHANNEL_CAPACITY);
            let relay_handle = thread::spawn({
                let parent_tx = (*parent_tx).clone();
                move || {
                    for chunk in sub_rx {
                        if parent_tx.send(chunk).is_err() {
                            break;
                        }
                    }
                }
            });
            let result = registry.execute_streaming_json(
                &tool_call,
                ToolOutputFormat::Text,
                sub_tx,
                x_credentials,
                working_dir,
                ctx,
                None,
            );
            // sub_tx is dropped when execute_streaming_json returns → relay drains.
            let _ = relay_handle.join();
            match result {
                Ok(output) => output,
                Err(e) => {
                    return Err(ToolExecError(format!(
                        "step {step_idx} ('{}') failed: {e}",
                        step.tool
                    )));
                }
            }
        } else {
            match registry.execute_json(
                &tool_call,
                ToolOutputFormat::Text,
                x_credentials,
                working_dir,
                ctx,
                None,
            ) {
                Ok(output) => output,
                Err(e) => {
                    return Err(ToolExecError(format!(
                        "step {step_idx} ('{}') failed: {e}",
                        step.tool
                    )));
                }
            }
        };

        // Stop on first error — the series cannot proceed past a failed step.
        if output.is_error {
            return Err(ToolExecError(format!(
                "step {step_idx} ('{}') failed: {}",
                step.tool, output.content
            )));
        }

        step_outputs.insert(step_idx, output.content);
    }

    let json = serde_json::to_string(&step_outputs)
        .map_err(|e| ToolExecError(format!("failed to serialize series results: {e}")))?;
    // Each step's content is individually capped, but N steps joined can far
    // exceed the shared byte budget; cap the aggregated JSON like every other
    // tool's final content so a long series cannot flood the transcript.
    Ok(finish_tool_output(&json, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::DaemonCommand;
    use crate::db::Store;
    use crate::sessions::SessionConfig;
    use crate::tools::MAX_TOOL_OUTPUT_BYTES;
    use crate::tools::ToolRegistry;
    use crate::tools::cancel::CancelHandle;
    use crate::tools::context::ToolContextSeed;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A simple echo tool used in tests.
    struct EchoTest {
        suffix: String,
    }

    impl Tool for EchoTest {
        type Args = serde_json::Value;
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "echo_test"
        }
        fn description(&self) -> &'static str {
            "echo args back"
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", self.name())
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn execute(
            &self,
            args: Self::Args,
            _x_credentials: Option<&ServiceCredential>,
            _working_dir: Option<&Path>,
            _ctx: Option<&ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            let content = serde_json::to_string(&args).unwrap_or_default();
            Ok(format!("{}{}", content, self.suffix))
        }
    }

    /// A tool that always fails.
    struct AlwaysFail;

    impl Tool for AlwaysFail {
        type Args = serde_json::Value;
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "always_fail"
        }
        fn description(&self) -> &'static str {
            "always fails"
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", self.name())
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn execute(
            &self,
            _args: Self::Args,
            _x_credentials: Option<&ServiceCredential>,
            _working_dir: Option<&Path>,
            _ctx: Option<&ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            Err(ToolExecError("intentional failure".to_string()))
        }
    }

    fn test_registry() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(EchoTest {
            suffix: String::new(),
        });
        reg.register(AlwaysFail);
        Arc::new(reg)
    }

    #[test]
    fn empty_steps_returns_empty_object() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput { steps: vec![] };
        let result = series.execute(input, None, None, None).unwrap();
        assert_eq!(result, "{}");
    }

    #[test]
    fn single_step_succeeds() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![SeriesStep {
                tool: "echo_test".into(),
                arguments: serde_json::json!({"msg": "hello"}),
            }],
        };
        let result = series.execute(input, None, None, None).unwrap();
        // result is a JSON-serialized HashMap — the inner value is
        // serde_json::to_string(&echo_test result) = "\"{\"msg\":\"hello\"}\"".
        let parsed: HashMap<String, String> = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed.contains_key("1"), "expected key '1', got {parsed:?}");
    }

    #[test]
    fn multiple_steps_all_succeed() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"step": 1}),
                },
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"step": 2}),
                },
            ],
        };
        let result = series.execute(input, None, None, None).unwrap();
        let parsed: HashMap<String, String> = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains_key("1"));
        assert!(parsed.contains_key("2"));
    }

    #[test]
    fn stops_on_first_error() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"step": 1}),
                },
                SeriesStep {
                    tool: "always_fail".into(),
                    arguments: serde_json::json!({}),
                },
                SeriesStep {
                    // This step should never execute.
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"step": 3}),
                },
            ],
        };
        let err = series.execute(input, None, None, None).unwrap_err();
        assert!(
            err.to_string().contains("step 2"),
            "error should mention step 2, got: {err}"
        );
        assert!(
            err.to_string().contains("always_fail"),
            "error should mention tool name, got: {err}"
        );
    }

    #[test]
    fn fails_on_first_step_error() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![SeriesStep {
                tool: "always_fail".into(),
                arguments: serde_json::json!({}),
            }],
        };
        let err = series.execute(input, None, None, None).unwrap_err();
        assert!(
            err.to_string().contains("step 1"),
            "error should mention step 1, got: {err}"
        );
    }

    #[test]
    fn substitution_replaces_step_references() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        // First step echoes {"msg":"hello"}.
        // Second step uses {{step_1}} — substitution should prevent the
        // literal string "{{step_1}}" from appearing in the arguments.
        let input = RunSeriesInput {
            steps: vec![
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"msg": "hello"}),
                },
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"previous": "{{step_1}}"}),
                },
            ],
        };
        let result = series.execute(input, None, None, None).unwrap();
        let parsed: HashMap<String, String> = serde_json::from_str(&result).unwrap();

        // Both steps must have succeeded.
        assert!(parsed.contains_key("1"), "step 1 should be present");
        assert!(parsed.contains_key("2"), "step 2 should be present");

        // Step 2's output must NOT contain the literal {{step_1}} placeholder
        // — that proves substitution ran.
        let step2_output = parsed.get("2").expect("step 2 should exist");
        assert!(
            !step2_output.contains("{{step_1}}"),
            "step 2 output should not contain raw placeholder, got: {step2_output}"
        );
    }

    #[test]
    fn unknown_tool_name_fails_step() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![SeriesStep {
                tool: "nonexistent_tool".into(),
                arguments: serde_json::json!({}),
            }],
        };
        let err = series.execute(input, None, None, None).unwrap_err();
        assert!(
            err.to_string().contains("step 1"),
            "error should mention step 1, got: {err}"
        );
    }

    #[test]
    fn multi_level_substitution_chain() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"data": "first"}),
                },
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"data": "{{step_1}}", "extra": "literal"}),
                },
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"combined": "{{step_2}}"}),
                },
            ],
        };
        let result = series.execute(input, None, None, None).unwrap();
        let parsed: HashMap<String, String> = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.len(), 3);
        // All three steps should have succeeded.
        for i in 1..=3 {
            assert!(
                parsed.contains_key(&i.to_string()),
                "step {i} should be present, got keys: {:?}",
                parsed.keys().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn substitution_no_match_returns_original() {
        let args = Value::String("just some text without placeholders".to_string());
        let outputs = HashMap::new();
        let result = substitute_args(&args, &outputs);
        assert_eq!(result, args);
    }

    #[test]
    fn substitution_with_nested_objects() {
        let args = serde_json::json!({
            "outer": {
                "inner": "prefix {{step_1}} suffix"
            },
            "list": ["a", "{{step_2}}", "b"]
        });
        let mut outputs = HashMap::new();
        outputs.insert(1, "result_one".to_string());
        outputs.insert(2, "result_two".to_string());

        let result = substitute_args(&args, &outputs);
        let obj = result.as_object().unwrap();
        assert_eq!(obj["outer"]["inner"], "prefix result_one suffix");
        assert_eq!(obj["list"][1], "result_two");
    }

    /// Test that the streaming path also works (smoke test).
    #[test]
    fn streaming_path_produces_same_result() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let input = RunSeriesInput {
            steps: vec![SeriesStep {
                tool: "echo_test".into(),
                arguments: serde_json::json!({"msg": "stream"}),
            }],
        };

        let (output_tx, output_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
        // Spawn a thread to drain the output channel (avoiding buffer deadlock).
        let _drainer = thread::spawn(move || {
            for _chunk in output_rx {
                // Discard streaming output in test.
            }
        });

        let result = series
            .execute_streaming(input, None, None, output_tx, None)
            .unwrap();
        let parsed: HashMap<String, String> = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed.contains_key("1"));
    }

    #[test]
    fn aggregated_json_is_capped_at_byte_budget() {
        // Each step's content is individually capped, but N steps joined can
        // far exceed the shared byte budget: the aggregated JSON must be
        // truncated with the shared marker so a long series cannot flood the
        // transcript.
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let big = "x".repeat(100 * 1024);
        let input = RunSeriesInput {
            steps: vec![
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"big": big.clone()}),
                },
                SeriesStep {
                    tool: "echo_test".into(),
                    arguments: serde_json::json!({"big": big}),
                },
            ],
        };

        let result = series.execute(input, None, None, None).unwrap();
        assert!(
            result.len() <= MAX_TOOL_OUTPUT_BYTES + 64,
            "aggregated JSON must fit budget + marker: {} bytes",
            result.len()
        );
        assert!(
            result.contains("...[truncated]"),
            "expected byte-cap marker"
        );
    }

    #[test]
    fn tool_registry_gone_returns_error() {
        let reg = Arc::new(ToolRegistry::new());
        let series = RunSeries::new(Arc::downgrade(&reg));
        drop(reg); // Registry is destroyed.

        let input = RunSeriesInput {
            steps: vec![SeriesStep {
                tool: "echo_test".into(),
                arguments: serde_json::json!({}),
            }],
        };
        let err = series.execute(input, None, None, None).unwrap_err();
        assert!(
            err.to_string().contains("ToolRegistry no longer available"),
            "expected registry-gone error, got: {err}"
        );
    }

    #[test]
    fn valid_tool_schema() {
        let reg = test_registry();
        let series = RunSeries::new(Arc::downgrade(&reg));
        let schema = series.schema();
        assert!(schema.is_object());
        let props = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("schema should have properties");
        assert!(
            props.contains_key("steps"),
            "schema should have 'steps' property"
        );
    }

    /// An echo tool that records each invocation. Whether a cancelled series ran
    /// a step has to be proved by the tool that would have run, not inferred from
    /// the series' error — the error alone would only say the series gave up.
    struct CountingEcho {
        runs: Arc<AtomicUsize>,
    }

    impl Tool for CountingEcho {
        type Args = serde_json::Value;
        type Return = String;
        type Error = ToolExecError;

        fn name(&self) -> &'static str {
            "counting_echo"
        }
        fn description(&self) -> &'static str {
            "echo args back and count the invocation"
        }
        fn describe_invocation(&self, _args: &Self::Args) -> String {
            format!("{}.", self.name())
        }
        fn return_string(ret: &Self::Return) -> String {
            ret.clone()
        }
        fn execute(
            &self,
            args: Self::Args,
            _x_credentials: Option<&ServiceCredential>,
            _working_dir: Option<&Path>,
            _ctx: Option<&ToolContext>,
        ) -> Result<Self::Return, Self::Error> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            Ok(serde_json::to_string(&args).unwrap_or_default())
        }
    }

    /// A registry whose only tool counts its invocations.
    fn counting_registry(runs: Arc<AtomicUsize>) -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(CountingEcho { runs });
        Arc::new(reg)
    }

    /// A context as the dispatcher builds one: a fresh cancel pair per call plus
    /// the cooperative flag beside it. The handle comes back with it so the test
    /// fires the call exactly the way the dispatcher does.
    ///
    /// The store is in-memory — this module tests the series' control flow, not
    /// redb's on-disk format, so it stays off the filesystem.
    fn call_context() -> (ToolContext, CancelHandle) {
        let (daemon_tx, _daemon_rx) = crossbeam_channel::unbounded::<DaemonCommand>();
        let db = Arc::new(Store::from_db(
            redb::Database::builder()
                .create_with_backend(redb::backends::InMemoryBackend::new())
                .expect("create in-memory test db"),
        ));
        let seed = ToolContextSeed::new(1, db, daemon_tx, &SessionConfig::default(), None, None);
        seed.for_call(None)
    }

    /// Two steps of the counting tool: the shortest series that would keep
    /// running work after its first step if the gate were missing.
    fn two_step_input() -> RunSeriesInput {
        RunSeriesInput {
            steps: vec![
                SeriesStep {
                    tool: "counting_echo".into(),
                    arguments: serde_json::json!({"step": 1}),
                },
                SeriesStep {
                    tool: "counting_echo".into(),
                    arguments: serde_json::json!({"step": 2}),
                },
            ],
        }
    }

    /// A cancelled call runs no step at all. The dispatcher fires the latch, so
    /// that is the path under test — and the invocation counter proves the first
    /// step never started, rather than that its result was discarded afterwards.
    #[test]
    fn a_cancelled_call_runs_no_step() {
        let runs = Arc::new(AtomicUsize::new(0));
        let reg = counting_registry(Arc::clone(&runs));
        let series = RunSeries::new(Arc::downgrade(&reg));
        let (ctx, handle) = call_context();
        handle.send();
        assert!(ctx.is_cancelled(), "the fired handle must latch the call");

        let err = series
            .execute(two_step_input(), None, None, Some(&ctx))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            cancelled_message("run_series"),
            "a cancelled series reports the cancel, not a per-step failure"
        );
        assert_eq!(
            runs.load(Ordering::Relaxed),
            0,
            "a cancelled series must start no step"
        );
    }

    /// A live call is unaffected: every step runs and the aggregate comes back
    /// with one entry per step.
    #[test]
    fn an_aggregate_from_a_live_call_is_unchanged() {
        let runs = Arc::new(AtomicUsize::new(0));
        let reg = counting_registry(Arc::clone(&runs));
        let series = RunSeries::new(Arc::downgrade(&reg));
        // The handle stays alive: a dropped handle is not a cancel, and this call
        // must stay live.
        let (ctx, _handle) = call_context();

        let result = series
            .execute(two_step_input(), None, None, Some(&ctx))
            .unwrap();
        let parsed: HashMap<String, String> = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed.len(), 2, "both steps must report: {parsed:?}");
        assert_eq!(runs.load(Ordering::Relaxed), 2, "both steps must run");
    }

    /// The cooperative flag is the other carrier of the same fact, and it is the
    /// only one a direct or nested call has — so the gate has to answer for it.
    #[test]
    fn a_call_cancelled_by_the_cooperative_flag_is_refused() {
        let runs = Arc::new(AtomicUsize::new(0));
        let reg = counting_registry(Arc::clone(&runs));
        let series = RunSeries::new(Arc::downgrade(&reg));
        let (ctx, _handle) = call_context();
        ctx.cancelled.store(true, Ordering::Relaxed);

        let err = series
            .execute(two_step_input(), None, None, Some(&ctx))
            .unwrap_err();
        assert_eq!(err.to_string(), cancelled_message("run_series"));
        assert_eq!(runs.load(Ordering::Relaxed), 0);
    }
}
