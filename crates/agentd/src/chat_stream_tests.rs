//! 客户端看到的会话流：模型长时间静默、会话离开内存、客户端断开、与上一个 run 交接时的行为。
use crate::{
    hub::{Hub, SessionHandle, SessionRequest},
    hung_fs_tests::eventually,
    sessions_tests::{client, hub, request, TempDir},
    store::Store,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, sync::Semaphore, task::JoinHandle, time::timeout};
use tower::ServiceExt;

const TOKEN: &str = "test-token";

struct Daemon {
    hub: Arc<Hub>,
    app: Router,
    /// 模型每次回复用掉一个 permit；没有 permit 时一直“思考”，不产生任何输出。
    replies: Arc<Semaphore>,
    _dir: TempDir,
}

impl Daemon {
    fn start() -> Self {
        let dir = TempDir::new();
        let (mut hub, script) = hub(&dir, |_| {});
        Arc::get_mut(&mut hub).unwrap().store = Store::open(&dir.0.join("state"), Duration::from_secs(60)).unwrap();
        let replies = Arc::new(Semaphore::new(0));
        *script.gate.lock().unwrap() = Some(replies.clone());
        Self { app: crate::http::test_router(hub.clone()), hub, replies, _dir: dir }
    }

    fn create(&self) -> Arc<SessionHandle> {
        self.hub.create_session(&client(&self.hub, "default"), SessionRequest::default()).unwrap()
    }

    /// 发出请求并返回尚未读取的响应体。
    async fn open(&self, method: &str, path: &str, body: Value) -> Body {
        let request = Request::builder().method(method).uri(path).header("content-type", "application/json").header("authorization", format!("Bearer {TOKEN}"));
        let response = self.app.clone().oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{method} {path}");
        response.into_body()
    }

    /// 在后台发一次 `/v1/chat`；中止返回的任务相当于客户端断开。
    fn chat(&self, body: Value) -> JoinHandle<(StatusCode, Value)> {
        let app = self.app.clone();
        tokio::spawn(async move { request(&app, "POST", "/v1/chat", TOKEN, Some(body)).await })
    }

    /// 向 `session` 发一次限时 60 秒的同步请求，在第 `nth` 次提交完成后断开。
    async fn abandoned_chat(&self, session: &SessionHandle, nth: u64) {
        let call = self.chat(json!({"message": "impatient", "sessionId": session.id, "timeoutSecs": 60}));
        eventually("the message was not submitted", async || session.run_generation.load(Ordering::Relaxed) == nth).await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
    }
}

/// 让 10 分钟过去，不真的等待。
async fn skip_ten_minutes() {
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(600)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_thinking_model_keeps_the_chat_stream_alive() {
    let d = Daemon::start();
    let mut body = d.open("POST", "/v1/chat", json!({"message": "hi", "stream": true})).await;
    // 之后只有在没有别的事可做时时间才前进：代理和客户端的读超时通常是一到几分钟
    tokio::time::pause();
    let comment = timeout(Duration::from_secs(60), async {
        while let Some(frame) = body.frame().await {
            if frame.unwrap().into_data().unwrap().starts_with(b":") {
                return true;
            }
        }
        false
    });
    assert_eq!(comment.await, Ok(true), "a minute without a single byte");
}

#[tokio::test]
async fn event_streams_end_when_the_session_leaves_memory() {
    for how in ["delete", "evict", "shutdown"] {
        let d = Daemon::start();
        let id = d.create().id.clone();
        let body = d.open("GET", &format!("/v1/sessions/{id}/events"), json!({})).await;
        match how {
            "delete" => assert_eq!(request(&d.app, "DELETE", &format!("/v1/sessions/{id}"), TOKEN, None).await.0, StatusCode::OK),
            "evict" => assert_eq!(d.hub.evict_idle(Instant::now() + Duration::from_secs(24 * 3600)), 1),
            _ => d.hub.abort_all().await,
        }
        assert!(timeout(Duration::from_secs(3), body.collect()).await.is_ok(), "{how}: the stream outlives its session (and keeps the whole context in memory)");
    }
}

#[tokio::test]
async fn a_disconnected_client_does_not_lift_the_time_limit() {
    let d = Daemon::start();
    let session = d.create();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let app = d.app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let body = json!({"message": "hi", "sessionId": session.id, "timeoutSecs": 1}).to_string();
    let head = format!("POST /v1/chat HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n", body.len());
    client.write_all((head + &body).as_bytes()).await.unwrap();
    eventually("the run did not start", async || session.agent.is_running()).await;
    drop(client);
    eventually("the run goes on without its time limit", async || !session.agent.is_running()).await;
    server.abort();
}

/// 没有人在等的同步请求到了时间限制，不能中止会话里别人的工作：无论 run 是别人启动的，还是别人后来加入的。
#[tokio::test]
async fn an_abandoned_request_never_aborts_the_work_of_others() {
    for joins_a_running_task in [true, false] {
        let d = Daemon::start();
        let session = d.create();
        let accept_task = async || {
            let (status, task) = d.chat(json!({"message": "important", "sessionId": session.id, "async": true, "timeoutSecs": 3600})).await.unwrap();
            assert_eq!(status, StatusCode::ACCEPTED, "{task}");
            format!("/v1/tasks/{}", task["taskId"].as_str().unwrap())
        };

        let mut task = String::new();
        if joins_a_running_task {
            task = accept_task().await;
        }
        d.abandoned_chat(&session, 1 + u64::from(joins_a_running_task)).await;
        if !joins_a_running_task {
            task = accept_task().await;
        }

        skip_ten_minutes().await;
        d.replies.add_permits(2);
        let mut result = Value::Null;
        eventually("the task did not finish", async || {
            result = request(&d.app, "GET", &task, TOKEN, None).await.1;
            result["status"] != "running"
        })
        .await;
        assert_eq!(result["status"], "succeeded", "joins_a_running_task={joins_a_running_task}: {result}");
    }
}

/// 客户端等不及就断开重试：这些请求都没有人在等了，也不能因为彼此的消息让 run 失去时间限制。
/// 更早的 run 已经回答的请求同样不算。
#[tokio::test]
async fn abandoned_requests_do_not_keep_a_run_going_for_each_other() {
    let d = Daemon::start();
    let session = d.create();
    d.replies.add_permits(1);
    assert_eq!(d.chat(json!({"message": "answered", "sessionId": session.id})).await.unwrap().0, StatusCode::OK);
    for nth in 2..=4 {
        d.abandoned_chat(&session, nth).await;
    }
    skip_ten_minutes().await;
    assert!(!session.agent.is_running(), "the run goes on without a time limit");
}

/// 请求到时限的那一刻，它的 run 可能刚好结束，而别人的下一个 run 已经开始。
#[tokio::test]
async fn a_late_timeout_does_not_abort_the_next_run() {
    let d = Daemon::start();
    let session = d.create();
    let submit = |text: &str| session.submit_message(agent_ai::Message::user_text(text), None).run;
    let finished = submit("first");
    d.replies.add_permits(1);
    eventually("the first run did not finish", async || !session.agent.is_running()).await;
    submit("second");
    assert!(!session.abandon_run(finished));
}

/// 手动压缩期间排队的请求也一样：处理它的 run 在压缩结束后才启动。压缩本身是别人的工作，不能因此中止。
#[tokio::test]
async fn a_request_abandoned_during_a_compaction_limits_only_its_run() {
    let d = Daemon::start();
    let session = d.create();
    let compaction = session.pause().unwrap();
    d.abandoned_chat(&session, 1).await;
    session.resume(compaction);
    assert!(session.agent.is_running());
    skip_ten_minutes().await;
    assert!(!session.agent.is_running(), "the run goes on without a time limit");

    let compaction = session.pause().unwrap();
    d.abandoned_chat(&session, 3).await;
    skip_ten_minutes().await;
    assert!(!compaction.token.is_cancelled(), "the compaction was aborted");
}

/// 手动压缩期间会话被删除或服务关机：排队的消息不能再启动 run，等着它的请求得到“已中止”。
#[tokio::test]
async fn messages_queued_during_a_compaction_do_not_outlive_their_session() {
    for how in ["delete", "shutdown"] {
        let d = Daemon::start();
        let session = d.create();
        let compaction = session.pause().unwrap();
        let queued = d.chat(json!({"message": "queued", "sessionId": session.id}));
        eventually("the message was not submitted", async || session.run_generation.load(Ordering::Relaxed) == 1).await;
        let (hub, id) = (d.hub.clone(), session.id.clone());
        let removal = tokio::spawn(async move {
            match how {
                "delete" => assert!(hub.delete_session(&client(&hub, "default"), &id, false).await.unwrap().is_some()),
                _ => hub.abort_all().await,
            }
        });
        compaction.token.cancelled().await;
        session.resume(compaction);
        let (status, answer) = timeout(Duration::from_secs(5), queued).await.unwrap_or_else(|_| panic!("{how}: the message still runs")).unwrap();
        assert_eq!((status, &answer["aborted"]), (StatusCode::OK, &json!(true)), "{how}: {answer}");
        assert_eq!(session.agent.message_count(), 0, "{how}: a run was started");
        removal.await.unwrap();
    }
}

/// 上一个 run 恰好在新消息提交期间结束：新任务必须得到自己的回答，而不是上一个问题的。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_never_reports_the_answer_to_the_previous_message() {
    let d = Daemon::start();
    let session = d.create();
    session.submit("first".into(), None);
    // 新请求停在提交前的 journal 写入上；这时放行第一条回复
    let stalled = d.hub.store.stall_task_journal();
    let submission = d.chat(json!({"message": "second", "sessionId": session.id, "async": true}));
    eventually("the second message was not submitted", async || d.hub.store.is_saving_new_task()).await;
    d.replies.add_permits(2);
    eventually("the first run did not finish", async || !session.agent.is_running()).await;
    drop(stalled);
    let (status, task) = submission.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{task}");
    let path = format!("/v1/tasks/{}", task["taskId"].as_str().unwrap());
    let mut task = Value::Null;
    eventually("the task did not finish", async || {
        task = request(&d.app, "GET", &path, TOKEN, None).await.1;
        task["status"] != "running"
    })
    .await;
    assert_eq!(task["result"]["text"], "reply 2", "{task}");
}
