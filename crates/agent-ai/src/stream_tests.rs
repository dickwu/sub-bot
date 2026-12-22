//! Streaming failures as they look on the wire, for every wire format: a scripted TCP server drives each step, so the
//! tests decide exactly when a connection stalls, resets or reports an error inside a 200 response.
use crate::{anthropic::AnthropicProvider, openai::OpenAiProvider, *};
use futures::{future::join_all, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// Far below the stream idle timeout (1800s by default) that would end these calls eventually.
const PROMPT: Duration = Duration::from_secs(5);

/// Does not look like a key (`sk-…`), as with OpenAI-compatible servers.
const KEY: &str = "test-key";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Wire {
    Chat,
    Responses,
    Anthropic,
}

const WIRES: [Wire; 3] = [Wire::Chat, Wire::Responses, Wire::Anthropic];

impl Wire {
    fn provider(self, url: &str) -> Box<dyn Provider> {
        let key = Secret::new(KEY);
        match self {
            Wire::Anthropic => Box::new(AnthropicProvider::new(key, Some(url.into()))),
            Wire::Chat | Wire::Responses => Box::new(OpenAiProvider::new(key, Some(url.into()))),
        }
    }

    fn stream(self, url: &str, max_retries: u32) -> EventStream {
        let request = Request {
            model: "test-model".into(),
            system_prompt: None,
            messages: vec![Message::user_text("hello")],
            tools: vec![],
            reasoning: None,
            raw_effort: false,
            thinking: None,
            api: if self == Wire::Chat { Api::Chat } else { Api::Responses },
            max_tokens: None,
            llm_max_retries: Some(max_retries),
            stream_idle_timeout: None,
        };
        self.provider(url).stream(request, CancellationToken::new())
    }

    /// Events that stream `text` and leave the message unfinished.
    fn partial(self, text: &str) -> String {
        match self {
            Wire::Chat => sse(&[json!({"choices": [{"delta": {"content": text}}]})]),
            Wire::Responses => sse(&[json!({"type": "response.output_text.delta", "delta": text})]),
            Wire::Anthropic => sse(&[
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            ]),
        }
    }

    /// Events of a complete answer.
    fn answer(self, text: &str) -> String {
        self.partial(text)
            + &match self {
                Wire::Chat => sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})]),
                Wire::Responses => sse(&[json!({"type": "response.completed", "response": {"status": "completed"}})]),
                Wire::Anthropic => sse(&[json!({"type": "content_block_stop", "index": 0}), json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}), json!({"type": "message_stop"})]),
            }
    }
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

struct Upstream {
    listener: TcpListener,
    url: String,
}

impl Upstream {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        Self { listener, url }
    }

    /// The next request, read completely and not answered yet.
    async fn request(&self) -> TcpStream {
        let (mut socket, _) = timeout(PROMPT, self.listener.accept()).await.expect("no request arrived").unwrap();
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
        let length = head.lines().find_map(|line| line.strip_prefix("content-length: ")).map_or(0, |n| n.parse().unwrap());
        socket.read_exact(&mut vec![0; length]).await.unwrap();
        socket
    }

    /// Answers the next request with a complete response.
    async fn respond(&self, body: &str) {
        let mut socket = self.request().await;
        begin(&mut socket, body).await;
    }
}

/// Starts a 200 response that lasts until the connection closes.
async fn begin(socket: &mut TcpStream, body: &str) {
    socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
}

async fn next(events: &mut EventStream) -> AssistantEvent {
    timeout(PROMPT, events.next()).await.expect("the call is stuck").expect("the stream ended early")
}

/// Skips content until the call is retried or over.
async fn outcome(events: &mut EventStream) -> AssistantEvent {
    loop {
        if let event @ (AssistantEvent::Retry { .. } | AssistantEvent::Done { .. } | AssistantEvent::Error { .. }) = next(events).await {
            return event;
        }
    }
}

/// Lets the paused clock run, 10 ms of real time per second, until `future` is done: that leaves the sockets the real
/// time they need.
async fn fast_forward<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::pin!(future);
    tokio::time::pause();
    loop {
        let second = async {
            // The clock does not move by itself while a blocking task runs.
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(10))).await.unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
        };
        tokio::select! {
            biased;
            output = &mut future => {
                tokio::time::resume();
                return output;
            }
            _ = second => {}
        }
    }
}

fn answer_text(event: AssistantEvent) -> String {
    match event {
        AssistantEvent::Done { message } => message.text(),
        other => panic!("expected an answer: {other:?}"),
    }
}

#[tokio::test]
async fn dropping_the_event_stream_closes_the_connection() {
    for wire in WIRES {
        let upstream = Upstream::start().await;
        let mut events = wire.stream(&upstream.url, 0);
        let mut socket = upstream.request().await;
        begin(&mut socket, &wire.partial("partial")).await;
        while !matches!(next(&mut events).await, AssistantEvent::TextDelta { .. }) {}
        // The model is "thinking" from here on: no byte arrives, so only the missing consumer can end the call.
        drop(events);
        let closed = timeout(PROMPT, socket.read_u8()).await;
        assert!(matches!(closed, Ok(Err(_))), "{wire:?}: the call goes on without a consumer");
    }
}

#[tokio::test]
async fn a_stalled_error_body_does_not_hold_up_the_retry() {
    let mut calls = vec![];
    for wire in WIRES {
        let upstream = Upstream::start().await;
        let events = wire.stream(&upstream.url, 1);
        let mut socket = upstream.request().await;
        socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 1000\r\n\r\nupstream").await.unwrap();
        calls.push((wire, upstream, events, socket));
    }
    // Past any reasonable wait for an error message, but nowhere near the stream idle timeout.
    let first = join_all(calls.iter_mut().map(|(_, _, events, _)| events.next()));
    let first = fast_forward(timeout(Duration::from_secs(60), first)).await.expect("waited for the rest of the error body");
    for ((wire, upstream, mut events, _socket), event) in calls.into_iter().zip(first) {
        match event.unwrap() {
            AssistantEvent::Retry { kind, reason, .. } => assert!(kind == "http_status" && reason.contains("503"), "{wire:?}: {kind} {reason}"),
            other => panic!("{wire:?}: {other:?}"),
        }
        upstream.respond(&wire.answer("ok")).await;
        assert_eq!(answer_text(outcome(&mut events).await), "ok", "{wire:?}");
    }
}

#[tokio::test]
async fn openai_server_faults_inside_the_stream_are_retried() {
    let fault = json!({"type": "server_error", "code": null, "message": "boom"});
    let failed = |code: &str| json!({"type": "response.failed", "response": {"status": "failed", "error": {"code": code, "message": "boom"}}});
    let mut calls = vec![];
    for (wire, event, kind) in [
        (Wire::Chat, json!({"error": fault}), "overloaded"),
        (Wire::Responses, json!({"type": "error", "error": fault}), "overloaded"),
        (Wire::Responses, json!({"type": "error", "code": "server_error", "message": "boom"}), "overloaded"),
        (Wire::Responses, failed("server_error"), "overloaded"),
        (Wire::Responses, failed("server_is_overloaded"), "overloaded"),
        (Wire::Responses, failed("rate_limit_exceeded"), "rate_limit"),
        (Wire::Responses, failed("slow_down"), "rate_limit"),
    ] {
        let upstream = Upstream::start().await;
        let events = wire.stream(&upstream.url, 1);
        upstream.respond(&(wire.partial("discarded") + &sse(std::slice::from_ref(&event)))).await;
        calls.push((wire, event, kind, upstream, events));
    }
    for (wire, event, expected, upstream, mut events) in calls {
        match outcome(&mut events).await {
            AssistantEvent::Retry { kind, reason, .. } => assert!(kind == expected && reason.contains("boom"), "{event}: {kind} {reason}"),
            other => panic!("{event}: {other:?}"),
        }
        upstream.respond(&wire.answer("ok")).await;
        assert_eq!(answer_text(outcome(&mut events).await), "ok", "{event}");
    }
}

#[tokio::test]
async fn openai_request_faults_inside_the_stream_are_final() {
    for code in ["invalid_prompt", "insufficient_quota", "credit_balance_exhausted", "context_length_exceeded"] {
        for (wire, event) in [
            (Wire::Chat, json!({"error": {"type": "invalid_request_error", "code": code, "message": "boom"}})),
            (Wire::Responses, json!({"type": "error", "code": code, "message": "boom"})),
            (Wire::Responses, json!({"type": "response.failed", "response": {"status": "failed", "error": {"code": code, "message": "boom"}}})),
        ] {
            let upstream = Upstream::start().await;
            let mut events = wire.stream(&upstream.url, 3);
            upstream.respond(&sse(std::slice::from_ref(&event))).await;
            match outcome(&mut events).await {
                AssistantEvent::Error { message } => assert!(message.error_message.as_deref().unwrap().contains("boom"), "{event}: {message:?}"),
                other => panic!("{event}: {other:?}"),
            }
        }
    }
}

/// Some gateways echo the key in their errors. The reason of a retry is logged and sent to clients like the final error.
#[tokio::test]
async fn errors_inside_the_stream_never_reveal_the_key() {
    let mut calls = vec![];
    for wire in WIRES {
        let fault = json!({"type": if wire == Wire::Anthropic { "overloaded_error" } else { "server_error" }, "message": format!("no capacity for {KEY}")});
        let body = sse(&[json!({"type": "error", "error": fault})]);
        let upstream = Upstream::start().await;
        let events = wire.stream(&upstream.url, 1);
        upstream.respond(&body).await;
        calls.push((wire, body, upstream, events));
    }
    for (wire, body, upstream, mut events) in calls {
        let AssistantEvent::Retry { reason, .. } = outcome(&mut events).await else { panic!("{wire:?}: not retried") };
        upstream.respond(&body).await;
        let AssistantEvent::Error { message } = outcome(&mut events).await else { panic!("{wire:?}: not over") };
        for text in [reason, message.error_message.unwrap()] {
            assert!(text.contains("no capacity for [redacted]"), "{wire:?}: {text}");
        }
    }
}

/// The same for the model list: its error is sent to clients and logged as the reason of a model choice.
#[tokio::test]
async fn model_list_errors_never_reveal_the_key() {
    for wire in [Wire::Chat, Wire::Anthropic] {
        let upstream = Upstream::start().await;
        let provider = wire.provider(&upstream.url);
        let reject = async {
            let mut socket = upstream.request().await;
            socket.write_all(format!("HTTP/1.1 401 Unauthorized\r\nconnection: close\r\n\r\nInvalid API key: {KEY}").as_bytes()).await.unwrap();
        };
        let (models, ()) = tokio::join!(provider.list_models(), reject);
        let error = models.unwrap_err();
        assert!(error.contains("HTTP 401") && error.ends_with("Invalid API key: [redacted]"), "{wire:?}: {error}");
    }
}

/// The space after `data:` is optional in SSE, and some OpenAI-compatible servers leave it out.
#[tokio::test]
async fn data_lines_do_not_need_a_space() {
    for wire in WIRES {
        let upstream = Upstream::start().await;
        let mut events = wire.stream(&upstream.url, 0);
        upstream.respond(&wire.answer("ok").replace("data: ", "data:")).await;
        assert_eq!(answer_text(outcome(&mut events).await), "ok", "{wire:?}");
    }
}
