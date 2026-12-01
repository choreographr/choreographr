// AGENTS.md permits unwrap/expect/panic in tests/ files, but clippy's
// allow-*-in-tests config only recognizes #[test]-annotated functions —
// helper fns in this file need this file-level allowance.
#![expect(clippy::expect_used, clippy::panic)]
use choreo_ai_protocols::openai::{
    ChatRequestMessage, OpenAiClient, OpenAiError, RequestAuth, RequestUploadedCallback,
    RetryCallback, ServiceConfig,
};
use choreo_ai_protocols::{ChatTurnRequest, ChatTurnResult, StreamEvent};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

// ── Helpers ───────────────────────────────────────────────────────

/// Build an HTTP response byte buffer.
fn http_response(status_line: &str, body: &str) -> Vec<u8> {
    format!(
        "{status_line}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len(),
    )
    .into_bytes()
}

/// Build an HTTP response byte buffer with extra headers.
///
/// `extra_headers` is spliced between the fixed headers and the blank line
/// (e.g. `"Retry-After: 172800\r\n"`).
fn http_response_with_headers(status_line: &str, extra_headers: &str, body: &str) -> Vec<u8> {
    format!(
        "{status_line}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         {extra_headers}\r\n\
         {body}",
        body.len(),
    )
    .into_bytes()
}

/// A 200 chat-completion response containing `text`.
fn ok_body(text: &str) -> String {
    format!(r#"{{"choices":[{{"message":{{"content":"{text}","tool_calls":[]}}}}]}}"#)
}

/// How long a test will wait for the mock server to report that it has answered
/// a request before cancelling anyway. Only a wedged mock reaches this; it is
/// there so the test fails as a timeout rather than hanging.
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Start a local TCP server that responds to each connection in order.
///
/// Returns the port, a receiver that yields `()` once per request the server has
/// read and answered, and a join handle. The report is the witness a test needs
/// when it must act only AFTER its request has provably reached the server: the
/// server sends it once the response is written, so a test that waits on it can
/// never race ahead of the request it depends on. The server is shut down when
/// the join handle is dropped (the test process exits).
fn spawn_http_server(responses: Vec<Vec<u8>>) -> (u16, mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("local_addr").port();

    let (answered_tx, answered_rx) = mpsc::channel::<()>();

    let handle = thread::spawn(move || {
        for response in &responses {
            let mut buf = [0u8; 4096];
            let (mut stream, _) = listener.accept().unwrap_or_else(|e| panic!("accept: {e}"));
            // Read the HTTP request (we don't care about the content).
            let _ = stream.read(&mut buf);
            stream
                .write_all(response)
                .unwrap_or_else(|e| panic!("write: {e}"));
            stream.flush().ok();
            // Announce only after the response is on the wire, so a waiter knows
            // the request was not just accepted but answered.
            let _ = answered_tx.send(());
            // Connection: close → client will open a new connection for the
            // next attempt, so the stream is dropped here.
        }
    });

    (port, answered_rx, handle)
}

// ── Tests ─────────────────────────────────────────────────────────

#[test]
#[ignore = "integration"]
fn retry_succeeds_with_callback() {
    let (port, _answered, _server) = spawn_http_server(vec![
        http_response(
            "HTTP/1.1 429 Too Many Requests",
            r#"{"error":"rate limited"}"#,
        ),
        http_response("HTTP/1.1 200 OK", &ok_body("hello from retry")),
    ]);

    let config = ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        retry_max_attempts: 3,
        retry_initial_backoff_ms: 10,
        retry_max_backoff_ms: 100,
        // Use chat-completions (not streaming) so `completion` is
        // synchronous and we get a clean text result.
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: false,
        ..ServiceConfig::default()
    };
    let client = OpenAiClient::new(
        config,
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let call_count = Arc::new(AtomicU32::new(0));
    let count = call_count.clone();
    let mut cb: Option<RetryCallback> = Some(Box::new(move |_attempt, _max, _delay| {
        count.fetch_add(1, Ordering::SeqCst);
    }));

    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let messages = [ChatRequestMessage::simple("user", "hello".into())];

    let result = client.chat_completion_turn(ChatTurnRequest {
        model: "retry-model",
        messages: &messages,
        tools: &[], // no tools
        thinking_effort: "off".to_string(),
        on_retry: &mut cb,
        on_uploaded: None,
        cancel_rx: Some(&cancel_rx),
        previous_response_id: None,
        programmatic_tool_calling: false,
        session_id: "42".to_string(),
        request_id: "7".to_string(),
        max_output_tokens_override: None,
        no_retry: false,
    });

    match result {
        Ok(ChatTurnResult::FinalText(final_text)) => {
            assert!(
                final_text.content.contains("hello from retry"),
                "content: {:?}",
                final_text.content
            );
        }
        Ok(other) => panic!("unexpected Ok variant: {other:?}"),
        Err(e) => panic!("expected Ok, got {e:?}"),
    }

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "callback should fire exactly once (one retry after 429)"
    );
}

#[test]
#[ignore = "integration"]
fn retry_cancelled_during_backoff() {
    // Server returns 429 and will NOT receive a second request because
    // the client should cancel during the backoff wait.
    let (port, answered, _server) = spawn_http_server(vec![http_response(
        "HTTP/1.1 429 Too Many Requests",
        r#"{"error":"rate limited"}"#,
    )]);

    let config = ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        // Use a long enough backoff so the cancel signal has time to
        // arrive before the wait expires.
        retry_max_attempts: 3,
        retry_initial_backoff_ms: 5000,
        retry_max_backoff_ms: 30000,
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: false,
        ..ServiceConfig::default()
    };
    let client = OpenAiClient::new(
        config,
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let (cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let messages = [ChatRequestMessage::simple("user", "hello".into())];

    // Cancel only once the server has answered the first attempt: the 429 is on
    // the wire and the client is in its backoff wait, so the cancel lands where
    // this test means it to. Waiting for that report removes the race a fixed
    // delay was papering over — the cancel can never arrive before the request
    // it is supposed to interrupt has started. The 5 s backoff leaves ample room
    // for the report to arrive first.
    thread::spawn(move || {
        let _ = answered.recv_timeout(RECEIPT_TIMEOUT);
        let _ = cancel_tx.send(());
    });

    let mut cb: Option<RetryCallback> = None;
    let result = client.chat_completion_turn(ChatTurnRequest {
        model: "retry-model",
        messages: &messages,
        tools: &[], // no tools
        thinking_effort: "off".to_string(),
        on_retry: &mut cb,
        on_uploaded: None,
        cancel_rx: Some(&cancel_rx),
        previous_response_id: None,
        programmatic_tool_calling: false,
        session_id: "42".to_string(),
        request_id: "7".to_string(),
        max_output_tokens_override: None,
        no_retry: false,
    });

    assert!(
        matches!(result, Err(OpenAiError::Cancelled)),
        "expected Cancelled, got {result:?}"
    );
}

#[test]
#[ignore = "integration"]
fn hard_rate_limit_fails_without_retrying() {
    // A 429 whose Retry-After exceeds the backoff budget must fail on the
    // FIRST attempt: the server sees exactly one connection and the retry
    // callback never fires.  Retrying here would just spam an endpoint that
    // cannot succeed and delay the real error.
    //
    // The hard-vs-transient decision is driven by the Retry-After header (the
    // HTTP contract) — not by the message text, which is display-only.
    let (port, _answered, _server) = spawn_http_server(vec![http_response_with_headers(
        "HTTP/1.1 429 Too Many Requests",
        "Retry-After: 172800\r\n",
        r#"{"error":{"message":"Weekly usage limit reached. Resets in 2 days."}}"#,
    )]);

    let config = ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        // Generous retry budget — a misclassified hard failure would show up
        // as additional connections / callback fires.
        retry_max_attempts: 6,
        retry_initial_backoff_ms: 10,
        retry_max_backoff_ms: 100,
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: false,
        ..ServiceConfig::default()
    };
    let client = OpenAiClient::new(
        config,
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let call_count = Arc::new(AtomicU32::new(0));
    let count = call_count.clone();
    let mut cb: Option<RetryCallback> = Some(Box::new(move |_attempt, _max, _delay| {
        count.fetch_add(1, Ordering::SeqCst);
    }));

    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let messages = [ChatRequestMessage::simple("user", "hello".into())];

    let result = client.chat_completion_turn(ChatTurnRequest {
        model: "retry-model",
        messages: &messages,
        tools: &[], // no tools
        thinking_effort: "off".to_string(),
        on_retry: &mut cb,
        on_uploaded: None,
        cancel_rx: Some(&cancel_rx),
        previous_response_id: None,
        programmatic_tool_calling: false,
        session_id: "42".to_string(),
        request_id: "7".to_string(),
        max_output_tokens_override: None,
        no_retry: false,
    });

    // The error surfaces the provider's message — the same terminal path
    // that renders `rate limited (429): …` for the user.
    let err = match result {
        Err(e @ OpenAiError::RateLimited { .. }) => e,
        other => panic!("expected RateLimited error, got {other:?}"),
    };
    assert!(
        err.to_string()
            .contains("Weekly usage limit reached. Resets in 2 days."),
        "detail must carry the provider message, got: {err}"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "hard failure must never trigger the retry callback"
    );
}

#[test]
#[ignore = "integration"]
fn server_503_with_long_retry_after_fails_without_retrying() {
    // RFC 7231 defines Retry-After for 503 just as for 429.  A 503 whose
    // Retry-After exceeds the backoff budget must fail on the FIRST attempt
    // (one connection, zero callback fires) instead of backoff-hammering an
    // endpoint the server said to leave alone.
    let (port, _answered, _server) = spawn_http_server(vec![http_response_with_headers(
        "HTTP/1.1 503 Service Unavailable",
        "Retry-After: 172800\r\n",
        r#"{"error":{"message":"Scheduled maintenance, back in two days."}}"#,
    )]);

    let config = ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        retry_max_attempts: 6,
        retry_initial_backoff_ms: 10,
        retry_max_backoff_ms: 100,
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: false,
        ..ServiceConfig::default()
    };
    let client = OpenAiClient::new(
        config,
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let call_count = Arc::new(AtomicU32::new(0));
    let count = call_count.clone();
    let mut cb: Option<RetryCallback> = Some(Box::new(move |_attempt, _max, _delay| {
        count.fetch_add(1, Ordering::SeqCst);
    }));

    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let messages = [ChatRequestMessage::simple("user", "hello".into())];

    let result = client.chat_completion_turn(ChatTurnRequest {
        model: "retry-model",
        messages: &messages,
        tools: &[],
        thinking_effort: "off".to_string(),
        on_retry: &mut cb,
        on_uploaded: None,
        cancel_rx: Some(&cancel_rx),
        previous_response_id: None,
        programmatic_tool_calling: false,
        session_id: "42".to_string(),
        request_id: "7".to_string(),
        max_output_tokens_override: None,
        no_retry: false,
    });

    assert!(
        matches!(result, Err(OpenAiError::ServerError { .. })),
        "expected ServerError, got {result:?}"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "hard 503 must never trigger the retry callback"
    );
}

#[test]
#[ignore = "integration"]
fn retry_after_in_budget_is_honored_on_503() {
    // A 503 whose Retry-After fits the budget is retried exactly once,
    // waiting the server's stated duration — not a shorter exponential
    // backoff.  The elapsed-time check proves the wait was the server's 1 s,
    // not the 10 ms initial backoff.
    let (port, _answered, _server) = spawn_http_server(vec![
        http_response_with_headers(
            "HTTP/1.1 503 Service Unavailable",
            "Retry-After: 1\r\n",
            r#"{"error":{"message":"Restarting in a second."}}"#,
        ),
        http_response("HTTP/1.1 200 OK", &ok_body("hello from retry")),
    ]);

    let config = ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        // Ceiling well above the 1 s Retry-After so the header fits the
        // budget and is honored verbatim.
        retry_max_attempts: 3,
        retry_initial_backoff_ms: 10,
        retry_max_backoff_ms: 30000,
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: false,
        ..ServiceConfig::default()
    };
    let client = OpenAiClient::new(
        config,
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let call_count = Arc::new(AtomicU32::new(0));
    let count = call_count.clone();
    let mut cb: Option<RetryCallback> = Some(Box::new(move |_attempt, _max, _delay| {
        count.fetch_add(1, Ordering::SeqCst);
    }));

    let (_cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();
    let messages = [ChatRequestMessage::simple("user", "hello".into())];

    let started = std::time::Instant::now();
    let result = client.chat_completion_turn(ChatTurnRequest {
        model: "retry-model",
        messages: &messages,
        tools: &[],
        thinking_effort: "off".to_string(),
        on_retry: &mut cb,
        on_uploaded: None,
        cancel_rx: Some(&cancel_rx),
        previous_response_id: None,
        programmatic_tool_calling: false,
        session_id: "42".to_string(),
        request_id: "7".to_string(),
        max_output_tokens_override: None,
        no_retry: false,
    });

    match result {
        Ok(ChatTurnResult::FinalText(final_text)) => {
            assert!(final_text.content.contains("hello from retry"));
        }
        Ok(other) => panic!("unexpected Ok variant: {other:?}"),
        Err(e) => panic!("expected Ok, got {e:?}"),
    }
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "exactly one retry after the 503"
    );
    // The wait must have been the server's Retry-After (1 s), not the 10 ms
    // initial backoff.  Generous lower floor to bound CI variance.
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "retry must honor the server's 1 s Retry-After, took {:?}",
        started.elapsed()
    );
}

/// Start a local TCP server that sends SSE events continuously.
///
/// The server emits an SSE chunk every 20ms so the client's cancellation
/// check can run between reads.  The returned sender allows the test to
/// request extra events before the timer-driven stream kicks in.
fn spawn_sse_server() -> (u16, mpsc::Sender<()>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("local_addr").port();

    let (tx, rx) = mpsc::channel::<()>();

    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);

        let headers = "HTTP/1.1 200 OK\r\n\
             Content-Type: text/event-stream\r\n\
             Cache-Control: no-cache\r\n\
             Connection: close\r\n\
             \r\n";
        stream.write_all(headers.as_bytes()).expect("write headers");
        stream.flush().ok();

        // Drain any immediate event requests from the test, then keep
        // sending events on a timer until the client disconnects.
        loop {
            // Check for explicit event requests (non-blocking).
            while let Ok(()) = rx.try_recv() {
                let event = "data: {\"choices\":[{\"delta\":{\"content\":\"chunk\"}}]}\n\n";
                if stream.write_all(event.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
            // Timer-driven event so the client's cancellation check fires.
            thread::sleep(Duration::from_millis(20));
            let event = "data: {\"choices\":[{\"delta\":{\"content\":\"chunk\"}}]}\n\n";
            if stream.write_all(event.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
        }
    });

    (port, tx, handle)
}

/// Helper: build a minimal client config for the local SSE server.
fn sse_test_config(port: u16) -> ServiceConfig {
    ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: true,
        retry_max_attempts: 1,
        ..ServiceConfig::default()
    }
}

#[test]
#[ignore = "integration"]
fn streaming_cancelled_during_sse_events() {
    let (port, event_tx, _server) = spawn_sse_server();
    let client = OpenAiClient::new(
        sse_test_config(port),
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let (cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();

    // Let a few SSE events through first.
    event_tx.send(()).ok();
    event_tx.send(()).ok();

    // Cancel only once an event has actually reached the callback: that is the
    // observable proof the request is in flight and the stream is being read,
    // the state this test means to interrupt. A fixed delay here was a race with
    // the request start; the callback firing is the event itself.
    let (event_seen_tx, event_seen_rx) = mpsc::channel::<()>();
    let cancel_handle = thread::spawn(move || {
        let _ = event_seen_rx.recv_timeout(RECEIPT_TIMEOUT);
        let _ = cancel_tx.send(());
    });

    let result = client.chat_completion_turn_streaming(
        ChatTurnRequest {
            model: "test-model",
            messages: &[ChatRequestMessage::simple("user", "hello".into())],
            tools: &[],
            thinking_effort: "off".to_string(),
            on_retry: &mut None,
            on_uploaded: None,
            cancel_rx: Some(&cancel_rx),
            previous_response_id: None,
            programmatic_tool_calling: false,
            session_id: "42".to_string(),
            request_id: "7".to_string(),
            max_output_tokens_override: None,
            no_retry: false,
        },
        |_event: StreamEvent| -> std::io::Result<()> {
            let _ = event_seen_tx.send(());
            Ok(())
        },
    );

    cancel_handle.join().ok();

    assert!(
        matches!(result, Err(OpenAiError::Cancelled)),
        "expected Cancelled, got {result:?}"
    );
}

#[test]
#[ignore = "integration"]
fn streaming_cancelled_before_first_event() {
    let (port, _event_tx, _server) = spawn_sse_server();
    let client = OpenAiClient::new(
        sse_test_config(port),
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let (cancel_tx, cancel_rx) = crossbeam_channel::unbounded::<()>();

    // Send cancel before the streaming call — the HTTP request hasn't been
    // made yet, so cancellation happens during the retry/connect phase.
    cancel_tx.send(()).ok();

    let result = client.chat_completion_turn_streaming(
        ChatTurnRequest {
            model: "test-model",
            messages: &[ChatRequestMessage::simple("user", "hello".into())],
            tools: &[],
            thinking_effort: "off".to_string(),
            on_retry: &mut None,
            on_uploaded: None,
            cancel_rx: Some(&cancel_rx),
            previous_response_id: None,
            programmatic_tool_calling: false,
            session_id: "42".to_string(),
            request_id: "7".to_string(),
            max_output_tokens_override: None,
            no_retry: false,
        },
        |_event: StreamEvent| -> std::io::Result<()> { Ok(()) },
    );

    assert!(
        matches!(result, Err(OpenAiError::Cancelled)),
        "expected Cancelled, got {result:?}"
    );
}

/// A provider configured non-streaming (`streaming: false`) still routes
/// through `chat_completion_turn_streaming`'s fallback dispatch, and that
/// fallback must fire the request-uploaded callback too — the daemon's
/// `Waiting` boundary — so the status sequence does not silently differ by
/// transport mode.  A regression here would drop `Waiting` for every
/// non-streaming provider.
#[test]
#[ignore = "integration"]
fn non_streaming_fallback_fires_accepted_callback() {
    let (port, _answered, _server) =
        spawn_http_server(vec![http_response("HTTP/1.1 200 OK", &ok_body("hello"))]);
    let config = ServiceConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        default_request_format: choreo_ai_protocols::openai::RequestFormat::ChatCompletions,
        streaming: false,
        ..ServiceConfig::default()
    };
    let client = OpenAiClient::new(
        config,
        RequestAuth::api_key("test-key"),
        &choreo_ai_protocols::SocketRegistry::new(),
    )
    .expect("OpenAiClient");

    let accepted = Arc::new(AtomicU32::new(0));
    let seen = accepted.clone();
    let cb: RequestUploadedCallback = Arc::new(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    });

    let messages = [ChatRequestMessage::simple("user", "hello".into())];
    let result = client.chat_completion_turn_streaming(
        ChatTurnRequest {
            model: "test-model",
            messages: &messages,
            tools: &[],
            thinking_effort: "off".to_string(),
            on_retry: &mut None,
            on_uploaded: Some(cb),
            cancel_rx: None,
            previous_response_id: None,
            programmatic_tool_calling: false,
            session_id: "42".to_string(),
            request_id: "7".to_string(),
            max_output_tokens_override: None,
            no_retry: false,
        },
        |_event: StreamEvent| -> std::io::Result<()> { Ok(()) },
    );

    assert!(
        result.is_ok(),
        "non-streaming fallback should succeed: {result:?}"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "the accepted callback fires exactly once for a non-streaming provider"
    );
}
