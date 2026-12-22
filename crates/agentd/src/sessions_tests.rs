//! 会话持久化 / 恢复 / 压缩的集成测试（faux 风格的脚本 provider，不访问网络）。
use crate::config::{sha256_hex, Client, Config};
use crate::hub::{Hub, SessionHandle, SessionRequest};
use crate::issues::Reporter;
use agent_ai::{AssistantEvent, AssistantMessage, Content, Message, Provider, Request, StopReason, ThinkingLevel, Usage};
use agent_core::AgentEvent;
use agent_session::{compaction as cp, Entry, Session, SessionMeta};
use axum::{
    body::{to_bytes, Body},
    http::{Request as HttpRequest, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tower::ServiceExt;

/// 脚本 provider：
/// - 摘要请求（系统提示为摘要提示）⇒ `SUMMARY-<n>`（用量 15），`fail_summary` 时返回错误；
/// - `/tool ...` 或工具结果之后 ⇒ 交给 FauxProvider（`tool_thinking` 时工具调用前加一个带签名的 thinking 块）；
/// - 其它 ⇒ 带签名 thinking 块 + `reply <n>`；`gate` 存在时等待一个 permit 再回复。
#[derive(Default)]
pub(crate) struct Script {
    pub seen: Mutex<Vec<Request>>,
    pub fail_summary: AtomicBool,
    pub gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    pub tool_thinking: AtomicBool,
    replies: AtomicUsize,
    summaries: AtomicUsize,
}

/// 重新打开刚刚释放的数据目录。flock 跟随打开的文件描述：并行测试里别的线程 fork 的子进程在 exec 之前会暂时
/// 持有它的副本（CI 上可复现），所以被占用时重试，最多 15 秒。
pub(crate) fn reopen<T>(open: impl Fn() -> anyhow::Result<T>) -> T {
    for _ in 0..1500 {
        match open() {
            Err(e) if e.is::<crate::store::DataDirLocked>() => std::thread::sleep(Duration::from_millis(10)),
            opened => return opened.unwrap(),
        }
    }
    panic!("the data directory is still locked");
}

pub(crate) fn is_summary(req: &Request) -> bool {
    req.system_prompt.as_deref() == Some(cp::SUMMARIZATION_SYSTEM_PROMPT)
}

fn first_text(m: Option<&Message>) -> String {
    match m {
        Some(Message::User { content, .. }) => content.iter().find_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None }).unwrap_or_default(),
        _ => String::new(),
    }
}

impl Script {
    pub fn summary_requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().iter().filter(|r| is_summary(r)).cloned().collect()
    }
    pub fn main_requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().iter().filter(|r| !is_summary(r)).cloned().collect()
    }
}

impl Provider for Script {
    fn id(&self) -> &str {
        "faux"
    }
    fn stream(&self, req: Request, cancel: tokio_util::sync::CancellationToken) -> agent_ai::EventStream {
        self.seen.lock().unwrap().push(req.clone());
        if is_summary(&req) {
            let n = self.summaries.fetch_add(1, Ordering::SeqCst) + 1;
            let event = if self.fail_summary.load(Ordering::SeqCst) {
                let mut m = AssistantMessage::failed(&req.model, StopReason::Error, "HTTP 500: summary backend down");
                m.usage.total_tokens = 3;
                AssistantEvent::Error { message: m }
            } else {
                let mut m = AssistantMessage::empty(&req.model);
                m.content.push(Content::Text { text: format!("SUMMARY-{n}") });
                m.usage = Usage { input: 10, output: 5, total_tokens: 15, ..Default::default() };
                AssistantEvent::Done { message: m }
            };
            return Box::pin(futures::stream::iter(vec![event]));
        }
        if matches!(req.messages.last(), Some(Message::ToolResult(_))) || first_text(req.messages.last()).starts_with("/tool ") {
            let stream = agent_ai::faux::FauxProvider.stream(req, cancel);
            if !self.tool_thinking.load(Ordering::SeqCst) {
                return stream;
            }
            return Box::pin(futures::StreamExt::map(stream, |event| match event {
                AssistantEvent::Done { mut message } if message.stop_reason == StopReason::ToolUse => {
                    message.content.insert(0, Content::Thinking { thinking: "tool thinking".into(), signature: Some("sig-tool".into()) });
                    AssistantEvent::Done { message }
                }
                other => other,
            }));
        }
        let n = self.replies.fetch_add(1, Ordering::SeqCst) + 1;
        let gate = self.gate.lock().unwrap().clone();
        Box::pin(futures::stream::once(async move {
            if let Some(gate) = gate {
                if let Ok(permit) = gate.acquire().await {
                    permit.forget();
                }
            }
            let mut m = AssistantMessage::empty(&req.model);
            m.content = vec![Content::Thinking { thinking: format!("thinking {n}"), signature: Some(format!("sig-{n}")) }, Content::Text { text: format!("reply {n}") }];
            AssistantEvent::Done { message: m }
        }))
    }
}

pub(crate) struct TempDir(pub PathBuf);
impl TempDir {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("sub-bot-sessions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    pub fn sessions(&self) -> PathBuf {
        self.0.join("sessions")
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn config(dir: &Path) -> Config {
    let mut cfg = Config::fallback("faux".into(), "test-token", std::env::current_dir().unwrap());
    cfg.data_dir = Some(dir.join("data"));
    cfg.pricing.source = crate::usage::prices::PricingSource::Builtin;
    cfg.profiles.get_mut("default").unwrap().load_context_files = false;
    cfg.clients.push(Client { name: "other".into(), token_sha256: sha256_hex("other-token"), profiles: vec!["default".into()], ..Default::default() });
    cfg
}

/// 持久化到 `<dir>/sessions` 的 hub；faux provider 换成脚本 provider。
pub(crate) fn hub(dir: &TempDir, edit: impl FnOnce(&mut Config)) -> (Arc<Hub>, Arc<Script>) {
    let mut cfg = config(&dir.0);
    edit(&mut cfg);
    let mut hub = Hub::new(cfg, "faux", Some(dir.sessions()), None).unwrap();
    let inner = Arc::get_mut(&mut hub).unwrap();
    let script = Arc::new(Script::default());
    inner.providers.insert("faux".into(), script.clone() as Arc<dyn Provider>);
    inner.issues = Reporter::new(&inner.config.alerts, None, vec![]);
    (hub, script)
}

/// 自动压缩总是触发（窗口 1000、阈值 1%），只保留最近的用户消息。
pub(crate) fn eager_compaction(cfg: &mut Config) {
    let p = cfg.profiles.get_mut("default").unwrap();
    p.context_window = Some(1000);
    p.compaction = Some(crate::compaction::CompactionConfig { threshold_pct: Some(1), keep_recent_tokens: Some(0), ..Default::default() });
}

/// 提交并收集事件直到 agent_settled。
pub(crate) async fn prompt(h: &Arc<SessionHandle>, text: &str) -> Vec<AgentEvent> {
    let mut rx = h.subscribe();
    h.submit(text.into(), None);
    collect(&mut rx).await
}

async fn collect(rx: &mut tokio::sync::broadcast::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut events = vec![];
        loop {
            match rx.recv().await {
                Ok(e @ AgentEvent::AgentSettled { .. }) => {
                    events.push(e);
                    return events;
                }
                Ok(e) => events.push(e),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return events,
            }
        }
    })
    .await
    .expect("settled")
}

/// 提交一次要执行很久的工具调用，并等它开始执行。
pub(crate) async fn start_long_tool(h: &Arc<SessionHandle>) {
    let mut events = h.subscribe();
    h.submit(r#"/tool bash {"command":"sleep 30"}"#.into(), None);
    let started = async { while !matches!(events.recv().await.unwrap(), AgentEvent::ToolExecutionStart { .. }) {} };
    tokio::time::timeout(Duration::from_secs(10), started).await.expect("the tool did not start");
}

fn compactions(events: &[AgentEvent]) -> Vec<Value> {
    events.iter().filter(|e| matches!(e, AgentEvent::Compaction { .. })).map(|e| serde_json::to_value(e).unwrap()).collect()
}

pub(crate) async fn request(app: &Router, method: &str, path: &str, token: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = HttpRequest::builder().method(method).uri(path).header("content-type", "application/json").header("authorization", format!("Bearer {token}"));
    let response = app.clone().oneshot(req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_else(Body::empty)).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// 足够长的提示，压缩后的估计一定小于压缩前（摘要消息本身约 30 token）
fn long(word: &str) -> String {
    format!("{word} {}", "lorem ipsum ".repeat(60))
}

pub(crate) fn client(hub: &Hub, name: &str) -> Client {
    hub.config.clients.iter().find(|c| c.name == name).unwrap().clone()
}

fn file_entries(path: &Path) -> Vec<Entry> {
    Session::open(path).unwrap().entries().to_vec()
}

#[tokio::test]
async fn resume_after_restart_restores_context_signatures_and_settings() {
    let dir = TempDir::new();
    let (hub1, _) = hub(&dir, |_| {});
    let me = client(&hub1, "default");
    let h = hub1.create_session(&me, SessionRequest { reasoning_effort: Some(ThinkingLevel::High), ..Default::default() }).unwrap();
    prompt(&h, "hello there").await;
    let (id, before, path) = (h.id.clone(), h.agent.messages().await, h.hooks.path().unwrap());
    assert_eq!(before.len(), 2);
    // 增量写入：文件内容与内存上下文一致，元数据含 cwd / 模型 / 推理强度 / 路由 / 标题
    let stored = Session::open(&path).unwrap();
    assert_eq!(stored.active_messages(), before);
    let meta = stored.meta();
    assert_eq!(
        (meta.client.as_deref(), meta.model.as_deref(), meta.requested_reasoning_effort, meta.title.as_deref()),
        (Some("default"), Some("faux"), Some(ThinkingLevel::High), Some("hello there"))
    );
    assert_eq!(meta.cwd.as_deref(), Some(h.cwd.as_path()));
    assert_eq!(meta.session_root.as_deref(), Some(h.session_root.as_path()));
    let Entry::Session { meta: Some(header), .. } = &stored.entries()[0] else { panic!("session header") };
    assert_eq!((&header.cwd, &header.session_root), (&meta.cwd, &meta.session_root));
    assert_eq!(meta.routing.as_ref().unwrap()["decided"], true);
    assert!(meta.system_prompt_sha256.is_some());
    drop((h, hub1));

    let (hub2, script) = hub(&dir, |_| {});
    let me = client(&hub2, "default");
    assert!(hub2.get(&me, &id).is_none());
    // 其它 client 看不到（也不会被加载）
    assert!(hub2.get_or_load(&client(&hub2, "other"), &id).await.unwrap().is_none());
    assert!(hub2.get(&me, &id).is_none());
    let h = hub2.get_or_load(&me, &id).await.unwrap().expect("rehydrated");
    assert_eq!(h.id, id);
    assert_eq!((Some(&h.cwd), Some(&h.session_root)), (meta.cwd.as_ref(), meta.session_root.as_ref()));
    assert_eq!(h.agent.messages().await, before);
    assert_eq!(h.requested_effort(), Some(ThinkingLevel::High));
    assert!(h.routing().decided);
    // 已收到过 prompt：depth 不能再改
    assert!(h.set_depth(crate::routing::Depth::Deep).is_err());
    prompt(&h, "again").await;
    // 签名 thinking 原样回放
    let replay = &script.main_requests()[0].messages;
    let Message::Assistant(a) = &replay[1] else { panic!("assistant") };
    assert_eq!(a.content[0], Content::Thinking { thinking: "thinking 1".into(), signature: Some("sig-1".into()) });
    // 追加到同一个文件
    assert_eq!(Session::open(&path).unwrap().active_messages(), h.agent.messages().await);
    assert_eq!(h.agent.messages().await.len(), 4);
    assert_eq!(agent_session::list_files(&dir.sessions().join("default")).len(), 1);
}

#[tokio::test]
async fn cwd_resume_preserves_pair_and_rechecks_policy() {
    use std::fs;
    let dir = TempDir::new();
    let workspace = dir.0.join("workspace");
    let extra = dir.0.join("extra");
    let job = extra.join("job");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir_all(&job).unwrap();
    fs::write(extra.join("AGENTS.md"), "newly reachable parent instruction").unwrap();
    fs::write(job.join("CLAUDE.md"), "job instruction").unwrap();
    fs::write(job.join("marker"), "job marker").unwrap();
    let job = fs::canonicalize(job).unwrap();
    let (hub1, _) = hub(&dir, |cfg| {
        let p = cfg.profiles.get_mut("default").unwrap();
        p.workspace_roots = vec![workspace.clone()];
        p.load_context_files = true;
    });
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest { cwd: Some(job.clone()), ..Default::default() }).unwrap();
    prompt(&h, "original history").await;
    let (id, path, history) = (h.id.clone(), h.hooks.path().unwrap(), h.agent.messages().await);
    drop((h, hub1));

    let (hub2, _) = hub(&dir, |cfg| {
        let p = cfg.profiles.get_mut("default").unwrap();
        p.workspace_roots = vec![extra];
        p.allowed_workspace_roots.clear();
        p.load_context_files = true;
    });
    let app = crate::http::test_router(hub2.clone());
    let uri = format!("/v1/sessions/{id}");
    let (status, rows) = request(&app, "GET", "/v1/sessions", "test-token", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows["sessions"][0]["inMemory"], false);
    assert_eq!(rows["sessions"][0]["sessionRoot"], json!(job));
    let (status, result) = request(&app, "POST", "/v1/chat", "test-token", Some(json!({"sessionId": id, "message": r#"/tool read {"path":"marker"}"#}))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["text"], "tool read returned: job marker");
    let (status, view) = request(&app, "GET", &uri, "test-token", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((view["cwd"].clone(), view["sessionRoot"].clone()), (json!(job), json!(job)));
    let h = hub2.get(&client(&hub2, "default"), &id).unwrap();
    let system = h.agent.config.system_prompt.as_deref().unwrap();
    assert!(system.contains("job instruction") && !system.contains("newly reachable parent instruction"));
    let messages = h.agent.messages().await;
    assert_eq!(&messages[..history.len()], history.as_slice());
    assert_eq!(Session::read(&path).unwrap().active_messages(), messages);
    assert_eq!(agent_session::list_files(&dir.sessions().join("default")).len(), 1);
    drop((h, app, hub2));

    let (hub3, _) = hub(&dir, |cfg| {
        let p = cfg.profiles.get_mut("default").unwrap();
        p.workspace_roots = vec![workspace];
        p.allowed_workspace_roots.clear();
    });
    let app = crate::http::test_router(hub3);
    let (status, body) = request(&app, "GET", &uri, "test-token", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "session cannot be resumed: cwd is not allowed in profile 'default' (allowedWorkspaceRoots plus workspaceRoots)");
}

#[tokio::test]
async fn cwd_resume_rejects_missing_redirected_or_invalid_saved_paths() {
    use std::{fs, os::unix::fs::symlink};
    let dir = TempDir::new();
    let root = dir.0.join("workspace");
    let cwd = root.join("sub");
    let target = dir.0.join("replacement");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir(&target).unwrap();
    let root = fs::canonicalize(root).unwrap();
    let cwd = fs::canonicalize(cwd).unwrap();
    let make = |saved_cwd: Option<PathBuf>, saved_root: PathBuf| {
        Session::create_with_meta(&dir.sessions().join("default"), "default", SessionMeta { cwd: saved_cwd, session_root: Some(saved_root), ..Default::default() }).unwrap().id
    };
    let good = make(Some(cwd.clone()), root.clone());
    let unrelated = make(Some(cwd.clone()), target.clone());
    let missing_root = make(Some(cwd.clone()), dir.0.join("missing"));
    let no_cwd = make(None, root.clone());
    let too_broad = make(Some(cwd.clone()), root.clone());
    let (hub, _) = hub(&dir, |cfg| cfg.profiles.get_mut("default").unwrap().workspace_roots = vec![cwd.clone()]);
    let app = crate::http::test_router(hub);
    let check = |id: String, cause: &'static str| {
        let app = app.clone();
        async move {
            let (status, body) = request(&app, "GET", &format!("/v1/sessions/{id}"), "test-token", None).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"], format!("session cannot be resumed: {cause}"));
        }
    };
    for id in [unrelated, missing_root, no_cwd] {
        check(id, "invalid stored sessionRoot: expected a canonical directory containing cwd").await;
    }
    check(too_broad, "stored sessionRoot exceeds the current context boundary").await;
    fs::remove_dir(&cwd).unwrap();
    check(good.clone(), "cwd does not exist").await;
    symlink(target, &cwd).unwrap();
    check(good, "stored cwd is no longer canonical").await;
}

#[tokio::test]
async fn cwd_legacy_sessions_derive_and_pin_root() {
    use std::fs;
    let dir = TempDir::new();
    let sub = dir.0.join("workspace/sub");
    fs::create_dir_all(&sub).unwrap();
    let sub = fs::canonicalize(sub).unwrap();
    let workspace = sub.parent().unwrap().to_owned();
    let dir_on_disk = dir.sessions().join("default");
    let only_cwd = Session::create_with_meta(&dir_on_disk, "default", SessionMeta { cwd: Some(sub.clone()), ..Default::default() }).unwrap();
    let v1 = Session::create(&dir_on_disk, "default").unwrap();
    let mut header = serde_json::to_value(&v1.entries()[0]).unwrap();
    header["version"] = json!(1);
    header.as_object_mut().unwrap().remove("meta");
    fs::write(&v1.path, format!("{header}\n")).unwrap();
    let (hub, _) = hub(&dir, |cfg| cfg.profiles.get_mut("default").unwrap().workspace_roots = vec![workspace.clone()]);
    let me = client(&hub, "default");
    let rows = hub.list_sessions(&me, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r["sessionRoot"].is_null()));
    for (original, expected_cwd) in [(only_cwd, sub), (v1, workspace.clone())] {
        assert_eq!(file_entries(&original.path).len(), 1, "listing is read-only");
        for _ in 0..2 {
            let h = hub.load_persisted(&me, &original.id).unwrap().unwrap();
            assert_eq!((&h.cwd, &h.session_root), (&expected_cwd, &workspace));
            let log = Session::read(&original.path).unwrap();
            assert_eq!(log.entries().len(), 2);
            assert_eq!(log.meta().cwd.as_ref(), Some(&expected_cwd));
            assert_eq!(log.meta().session_root.as_ref(), Some(&workspace));
            for in_memory in [true, false] {
                if !in_memory {
                    hub.remove(&me, &h.id);
                }
                let rows = hub.list_sessions(&me, 10).await.unwrap();
                let row = rows.iter().find(|r| r["sessionId"] == h.id).unwrap();
                assert_eq!((row["inMemory"].clone(), row["sessionRoot"].clone()), (json!(in_memory), json!(workspace)));
            }
        }
    }
}

#[tokio::test]
async fn http_rehydrates_lists_purges_and_rejects_bad_ids() {
    let dir = TempDir::new();
    let (hub1, _) = hub(&dir, |_| {});
    let app1 = crate::http::test_router(hub1.clone());
    let (_, a) = request(&app1, "POST", "/v1/chat", "test-token", Some(json!({"message": "first task"}))).await;
    let a = a["sessionId"].as_str().unwrap().to_string();
    let (status, b) = request(&app1, "POST", "/v1/sessions", "test-token", None).await;
    assert_eq!(status, StatusCode::CREATED);
    let b = b["sessionId"].as_str().unwrap().to_string();
    let (_, listed) = request(&app1, "GET", "/v1/sessions", "test-token", None).await;
    assert!(listed["sessions"].as_array().unwrap().iter().all(|s| s["inMemory"] == true && s["persisted"] == true));
    hub1.abort_all().await;
    drop((app1, hub1));

    let (hub2, _) = hub(&dir, |_| {});
    let app = crate::http::test_router(hub2.clone());
    let (status, listed) = request(&app, "GET", "/v1/sessions", "test-token", None).await;
    assert_eq!(status, StatusCode::OK);
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let row_a = sessions.iter().find(|s| s["sessionId"] == a.as_str()).unwrap();
    assert_eq!((row_a["inMemory"].clone(), row_a["running"].clone(), row_a["persisted"].clone()), (json!(false), json!(false), json!(true)));
    assert_eq!((row_a["title"].clone(), row_a["messageCount"].clone(), row_a["ephemeral"].clone(), row_a["profile"].clone()), (json!("first task"), json!(2), json!(true), json!("default")));
    assert!(row_a["createdAt"].as_u64().unwrap() > 0 && row_a["updatedAt"].as_u64().unwrap() > 0);
    // 按 updatedAt 倒序；limit
    let updated: Vec<u64> = sessions.iter().map(|s| s["updatedAt"].as_u64().unwrap()).collect();
    assert!(updated.windows(2).all(|w| w[0] >= w[1]));
    assert_eq!(request(&app, "GET", "/v1/sessions?limit=1", "test-token", None).await.1["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(request(&app, "GET", "/v1/sessions?limit=0", "test-token", None).await.0, StatusCode::BAD_REQUEST);
    // owner 隔离：其它 client 列表为空，访问 404 且不会加载
    assert_eq!(request(&app, "GET", "/v1/sessions", "other-token", None).await.1["sessions"], json!([]));
    for path in [format!("/v1/sessions/{b}"), format!("/v1/sessions/{b}/messages"), format!("/v1/sessions/{b}/events")] {
        assert_eq!(request(&app, "GET", &path, "other-token", None).await.0, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(request(&app, "DELETE", &format!("/v1/sessions/{b}?purge=true"), "other-token", None).await.0, StatusCode::NOT_FOUND);
    assert!(hub2.get(&client(&hub2, "default"), &b).is_none());
    // 非法 id：路径穿越 / 非规范 UUID ⇒ 404，不访问磁盘
    std::fs::write(dir.0.join("secret.jsonl"), "{}").unwrap();
    for bad in ["..%2F..%2Fsecret", "..%2Fsecret.jsonl", "%2E%2E", &a.to_uppercase(), &a.replace('-', ""), &format!("{a}%2F..")] {
        for path in [format!("/v1/sessions/{bad}"), format!("/v1/sessions/{bad}/messages")] {
            assert_eq!(request(&app, "GET", &path, "test-token", None).await.0, StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(request(&app, "POST", "/v1/chat", "test-token", Some(json!({"message": "x", "sessionId": bad}))).await.0, StatusCode::NOT_FOUND);
    }
    // 任何会话路由都按需恢复；继续对话写入同一文件
    let (status, messages) = request(&app, "GET", &format!("/v1/sessions/{a}/messages"), "test-token", None).await;
    assert_eq!((status, messages["messages"].as_array().unwrap().len()), (StatusCode::OK, 2));
    let (status, reply) = request(&app, "POST", "/v1/chat", "test-token", Some(json!({"message": "continue", "sessionId": a}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["sessionId"], a.as_str());
    let (status, view) = request(&app, "GET", &format!("/v1/sessions/{b}"), "test-token", None).await;
    assert_eq!((status, view["sessionId"].clone()), (StatusCode::OK, json!(b)));
    let listed = request(&app, "GET", "/v1/sessions", "test-token", None).await.1;
    let row_a = listed["sessions"].as_array().unwrap().iter().find(|s| s["sessionId"] == a.as_str()).unwrap().clone();
    assert_eq!((row_a["inMemory"].clone(), row_a["messageCount"].clone()), (json!(true), json!(4)));
    // DELETE：默认只删内存（之后仍可恢复）；purge 删除 JSONL
    let path_a = hub2.get(&client(&hub2, "default"), &a).unwrap().hooks.path().unwrap();
    let (status, body) = request(&app, "DELETE", &format!("/v1/sessions/{a}"), "test-token", None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"deleted": true, "inMemory": true, "purged": false})));
    assert!(path_a.exists());
    let (status, body) = request(&app, "DELETE", &format!("/v1/sessions/{a}"), "test-token", None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"deleted": true, "inMemory": false, "purged": false})));
    let (status, body) = request(&app, "DELETE", &format!("/v1/sessions/{a}?purge=true"), "test-token", None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"deleted": true, "inMemory": false, "purged": true})));
    assert!(!path_a.exists());
    assert_eq!(request(&app, "GET", &format!("/v1/sessions/{a}"), "test-token", None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(request(&app, "DELETE", &format!("/v1/sessions/{a}"), "test-token", None).await.0, StatusCode::NOT_FOUND);
    // 内存中的会话 + purge
    let (status, body) = request(&app, "DELETE", &format!("/v1/sessions/{b}?purge=true"), "test-token", None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({"deleted": true, "inMemory": true, "purged": true})));
    assert!(agent_session::list_files(&dir.sessions().join("default")).is_empty());
    assert!(dir.0.join("secret.jsonl").exists());
}

#[tokio::test]
async fn auto_compaction_is_cumulative_persisted_and_reloads() {
    let dir = TempDir::new();
    let (hub1, script) = hub(&dir, eager_compaction);
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
    // 只有一条消息：没有可压缩的内容
    assert!(compactions(&prompt(&h, &long("one")).await).is_empty());
    let events = prompt(&h, &long("two")).await;
    let c = compactions(&events);
    assert_eq!(c.len(), 2, "{c:?}");
    assert_eq!((c[0]["type"].clone(), c[0]["reason"].clone(), c[0]["phase"].clone()), (json!("compaction"), json!("auto"), json!("start")));
    assert_eq!((c[1]["phase"].clone(), c[1]["summaryChars"].clone()), (json!("end"), json!(9)));
    assert!(c[1]["tokensBefore"].as_u64().unwrap() > c[1]["tokensAfter"].as_u64().unwrap());
    assert!(c[1]["firstKeptEntryId"].is_string() && c[1]["durationMs"].is_u64() && c[1].get("error").is_none());
    assert_eq!(c[1]["usage"]["totalTokens"], 15);
    // 摘要请求：无工具、固定系统提示，不发送签名
    let summaries = script.summary_requests();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].tools.is_empty() && summaries[0].messages.len() == 1);
    let prompt_text = first_text(summaries[0].messages.first());
    assert!(prompt_text.contains("[User]: one") && prompt_text.contains("[Assistant thinking]: thinking 1") && !prompt_text.contains("sig-1"));
    assert!(!prompt_text.contains("previous-summary"));
    // 模型看到的是 [摘要, two]
    let sent = script.main_requests().last().unwrap().messages.clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], cp::summary_message("SUMMARY-1"));
    assert_eq!(first_text(sent.get(1)), long("two"));
    // 第二次压缩是累积的：带上上一次摘要
    let c = compactions(&prompt(&h, &long("three")).await);
    assert_eq!(c.len(), 2);
    let second = first_text(script.summary_requests()[1].messages.first());
    assert!(second.contains("<previous-summary>\nSUMMARY-1\n</previous-summary>") && second.contains("[User]: two"), "{second}");
    let context = h.agent.messages().await;
    assert_eq!(context[0], cp::summary_message("SUMMARY-2"));
    assert_eq!(context.len(), 3);
    assert_eq!(h.hooks.compaction_usage().total_tokens, 30);
    // JSONL：两条 compaction 条目；重启后得到压缩后的上下文
    let path = h.hooks.path().unwrap();
    let entries = file_entries(&path);
    let written: Vec<_> = entries
        .iter()
        .filter_map(|e| if let Entry::Compaction { summary, tokens_before, tokens_after, .. } = e { Some((summary.clone(), tokens_before.is_some(), tokens_after.is_some())) } else { None })
        .collect();
    assert_eq!(written, [("SUMMARY-1".to_string(), true, true), ("SUMMARY-2".to_string(), true, true)]);
    let id = h.id.clone();
    drop((h, hub1));
    let (hub2, script2) = hub(&dir, eager_compaction);
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().unwrap();
    assert_eq!(h.agent.messages().await, context);
    // 恢复后的第三次压缩仍然累积
    prompt(&h, "four").await;
    assert!(first_text(script2.summary_requests()[0].messages.first()).contains("<previous-summary>\nSUMMARY-2\n</previous-summary>"));
}

#[tokio::test]
async fn compaction_strips_kept_thinking_and_keeps_tool_pairs() {
    let script = Script::default();
    let mut a1 = AssistantMessage::empty("m");
    a1.content = vec![
        Content::Thinking { thinking: "t1".into(), signature: Some("SIG-ONE".into()) },
        Content::ToolCall(agent_ai::ToolCall { id: "c1".into(), name: "read".into(), arguments: json!({"path": "a.rs"}) }),
    ];
    a1.stop_reason = StopReason::ToolUse;
    let mut a2 = AssistantMessage::empty("m");
    a2.content = vec![Content::Thinking { thinking: "t2".into(), signature: Some("SIG-TWO".into()) }, Content::RedactedThinking { data: "OPAQUE".into() }, Content::Text { text: "done".into() }];
    let result = |id: &str| {
        Message::ToolResult(agent_ai::ToolResultMessage { tool_call_id: id.into(), tool_name: "read".into(), content: vec![Content::Text { text: "x".repeat(400) }], is_error: false, timestamp: 0 })
    };
    let mut a3 = a1.clone();
    a3.content[1] = Content::ToolCall(agent_ai::ToolCall { id: "c2".into(), name: "edit".into(), arguments: json!({"path": "b.rs"}) });
    let messages = vec![Message::user_text("q1"), Message::Assistant(a1.clone()), result("c1"), Message::Assistant(a2.clone()), Message::user_text("q2"), Message::Assistant(a3.clone()), result("c2")];
    // 预算落在最后的工具结果上 ⇒ 切在发出调用的助手消息前（拆开回合），工具配对完整保留
    let cut = cp::find_cut_point(&messages, 50).unwrap();
    assert_eq!((cut.cut, cut.split_turn), (5, true));
    let call = crate::compaction::SummaryCall { provider: &script, model: "m", api: agent_ai::Api::Auto, max_tokens: 1000, llm_max_retries: None, stream_idle_timeout: None };
    let outcome = crate::compaction::compact(&call, &messages, cut, 0, Some("keep file names"), Default::default()).await.unwrap();
    // 保留的助手消息去掉了签名 thinking（Anthropic 的签名绑定到已被摘要改写的前缀），tool_use / tool_result 配对完整
    let mut a3_kept = a3.clone();
    a3_kept.content.remove(0);
    assert_eq!(outcome.context, vec![cp::summary_message("SUMMARY-1"), Message::Assistant(a3_kept), result("c2")]);
    let prompt_text = first_text(script.summary_requests()[0].messages.first());
    assert!(prompt_text.contains("[User]: q2") && prompt_text.contains("keep file names") && prompt_text.contains("read: a.rs"));
    for secret in ["SIG-ONE", "SIG-TWO", "OPAQUE"] {
        assert!(!prompt_text.contains(secret));
    }
    // 用户边界优先：预算点之后有用户消息时整轮保留
    let cut = cp::find_cut_point(&messages[..5], 1).unwrap();
    assert_eq!((cut.cut, cut.split_turn), (4, false));
}

#[tokio::test]
async fn auto_compaction_failure_warns_and_run_continues() {
    let dir = TempDir::new();
    let (hub, script) = hub(&dir, eager_compaction);
    script.fail_summary.store(true, Ordering::SeqCst);
    let h = hub.create_session(&client(&hub, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "one").await;
    let events = prompt(&h, "two").await;
    let c = compactions(&events);
    assert_eq!(c.len(), 2);
    assert_eq!(c[1]["error"], "HTTP 500: summary backend down");
    assert_eq!(c[1]["usage"]["totalTokens"], 3);
    // 不压缩，照常回复
    let context = h.agent.messages().await;
    assert_eq!(context.len(), 4);
    let Message::Assistant(last) = context.last().unwrap() else { panic!("assistant") };
    assert_eq!((last.text(), last.error_message.clone()), ("reply 2".to_string(), None));
    assert!(!file_entries(&h.hooks.path().unwrap()).iter().any(|e| matches!(e, Entry::Compaction { .. })));
    // 失败后短时间内不再自动尝试
    prompt(&h, "three").await;
    assert_eq!(script.summary_requests().len(), 1);
    assert_eq!(h.hooks.compaction_usage().total_tokens, 3);
    hub.issues.flush(Duration::from_secs(1)).await;
    let issues = hub.issues.recent(None, 0, 100);
    let failed: Vec<_> = issues.iter().filter(|e| e.kind == "compaction_failed").collect();
    assert_eq!(failed.len(), 1, "{issues:?}");
    assert_eq!(failed[0].severity, crate::issues::Severity::Warn);
    assert_eq!(failed[0].details["reason"], "auto");
    assert!(!issues.iter().any(|e| e.kind == "log_warn"), "{issues:?}");
}

#[tokio::test]
async fn manual_compact_endpoint_conflict_success_and_noop() {
    let dir = TempDir::new();
    let (hub, script) = hub(&dir, |cfg| {
        cfg.profiles.get_mut("default").unwrap().compaction = Some(crate::compaction::CompactionConfig { enabled: Some(false), keep_recent_tokens: Some(0), ..Default::default() });
    });
    let app = crate::http::test_router(hub.clone());
    let (_, created) = request(&app, "POST", "/v1/sessions", "test-token", None).await;
    let id = created["sessionId"].as_str().unwrap().to_string();
    let path = format!("/v1/sessions/{id}/compact");
    // 什么都没有：200，compacted false
    let (status, body) = request(&app, "POST", &path, "test-token", None).await;
    assert_eq!((status, body["compacted"].clone()), (StatusCode::OK, json!(false)));
    assert_eq!(request(&app, "POST", &path, "test-token", Some(json!({"bogus": 1}))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(request(&app, "POST", &path, "other-token", None).await.0, StatusCode::NOT_FOUND);
    let h = hub.get(&client(&hub, "default"), &id).unwrap();
    prompt(&h, &long("one")).await;
    // 运行中 ⇒ 409
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *script.gate.lock().unwrap() = Some(gate.clone());
    let mut rx = h.subscribe();
    h.submit(long("two"), None);
    let (status, body) = request(&app, "POST", &path, "test-token", Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("running"));
    gate.add_permits(1);
    collect(&mut rx).await;
    *script.gate.lock().unwrap() = None;
    // 空闲 ⇒ 200；enabled:false 只关闭自动压缩
    assert!(script.summary_requests().is_empty());
    let mut rx = h.subscribe();
    let (status, body) = request(&app, "POST", &path, "test-token", Some(json!({"instructions": "focus on the failing test"}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["compacted"], true);
    assert!(body["tokensBefore"].as_u64().unwrap() > body["tokensAfter"].as_u64().unwrap());
    assert_eq!(body["summaryChars"], 9);
    let first_kept = body["firstKeptEntryId"].as_str().unwrap().to_string();
    assert!(first_text(script.summary_requests()[0].messages.first()).contains("focus on the failing test"));
    let mut events = vec![];
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    let c = compactions(&events);
    assert_eq!((c.len(), c[0]["reason"].clone(), c[1]["firstKeptEntryId"].clone()), (2, json!("manual"), json!(first_kept)));
    // 保留了最后一条助手消息（keepRecentTokens 0 ⇒ 预算落在最后一条消息上）
    let context = h.agent.messages().await;
    assert_eq!(context[0], cp::summary_message("SUMMARY-1"));
    assert_eq!(Session::open(&h.hooks.path().unwrap()).unwrap().active_messages(), context);
    assert!(!h.agent.is_running());
    // 压缩后会话照常继续
    prompt(&h, "three").await;
    assert_eq!(script.main_requests().last().unwrap().messages[0], cp::summary_message("SUMMARY-1"));
}

#[tokio::test]
async fn prompts_submitted_during_manual_compaction_run_afterwards() {
    let dir = TempDir::new();
    let (hub, script) = hub(&dir, |cfg| {
        cfg.profiles.get_mut("default").unwrap().compaction = Some(crate::compaction::CompactionConfig { enabled: Some(false), keep_recent_tokens: Some(0), ..Default::default() });
    });
    let h = hub.create_session(&client(&hub, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "one").await;
    prompt(&h, "two").await;
    let guard = h.pause().unwrap();
    assert!(h.agent.is_running());
    assert!(matches!(h.compact(None).await, Err(crate::sessions::CompactError::Busy)));
    assert_eq!(h.submit("queued".into(), None), agent_core::Disposition::QueuedFollowUp);
    let mut rx = h.subscribe();
    h.resume(guard);
    collect(&mut rx).await;
    assert_eq!(first_text(script.main_requests().last().unwrap().messages.last()), "queued");
}

#[tokio::test]
async fn interrupted_tool_call_is_repaired_on_resume() {
    let dir = TempDir::new();
    let (hub1, _) = hub(&dir, |_| {});
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
    let (id, path) = (h.id.clone(), h.hooks.path().unwrap());
    drop((h, hub1));
    // 模拟崩溃：助手发出工具调用后进程退出，没有工具结果
    let mut s = Session::open(&path).unwrap();
    s.append_message(Message::user_text("run it")).unwrap();
    let mut a = AssistantMessage::empty("faux");
    a.content.push(Content::ToolCall(agent_ai::ToolCall { id: "call-1".into(), name: "bash".into(), arguments: json!({"command": "sleep 100"}) }));
    a.stop_reason = StopReason::ToolUse;
    s.append_message(Message::Assistant(a)).unwrap();
    drop(s);
    let (hub2, script) = hub(&dir, |_| {});
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().unwrap();
    let context = h.agent.messages().await;
    let Some(Message::ToolResult(r)) = context.last() else { panic!("tool result expected: {context:?}") };
    assert_eq!((r.tool_call_id.as_str(), r.is_error), ("call-1", true));
    assert_eq!(r.content, vec![Content::Text { text: agent_session::INTERRUPTED_TOOL_TEXT.into() }]);
    assert_eq!(Session::open(&path).unwrap().active_messages(), context);
    hub2.issues.flush(Duration::from_secs(1)).await;
    assert!(hub2.issues.recent(None, 0, 100).iter().any(|e| e.kind == "tool_interrupted"));
    // 继续：模型收到配对完整的 tool_use / tool_result
    prompt(&h, "status?").await;
    let sent = &script.main_requests()[0].messages;
    assert!(matches!(&sent[1], Message::Assistant(a) if a.tool_calls()[0].id == "call-1"));
    assert!(matches!(&sent[2], Message::ToolResult(r) if r.tool_call_id == "call-1"));
}

#[tokio::test]
async fn resume_failures_and_persistence_disabled() {
    let dir = TempDir::new();
    let old = dir.0.join("old");
    let other = dir.0.join("other");
    std::fs::create_dir(&old).unwrap();
    std::fs::create_dir(&other).unwrap();
    let (hub1, _) = hub(&dir, |cfg| cfg.profiles.get_mut("default").unwrap().workspace_roots = vec![old]);
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
    let (id, path) = (h.id.clone(), h.hooks.path().unwrap());
    drop((h, hub1));
    // profile 不再允许原 cwd ⇒ 409（ResumeFailed）
    let (hub2, _) = hub(&dir, |cfg| {
        let p = cfg.profiles.get_mut("default").unwrap();
        p.workspace_roots = vec![other];
        p.allowed_workspace_roots.clear();
    });
    let app = crate::http::test_router(hub2.clone());
    let (status, body) = request(&app, "GET", &format!("/v1/sessions/{id}"), "test-token", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().starts_with("session cannot be resumed: "));
    // 损坏文件 ⇒ 409，不 panic
    std::fs::write(&path, "not json\n{}\n").unwrap();
    let (hub3, _) = hub(&dir, |_| {});
    assert!(hub3.get_or_load(&client(&hub3, "default"), &id).await.err().unwrap().is::<crate::sessions::ResumeFailed>());
    // 不持久化：没有文件，也不能恢复
    let mut hub4 = Hub::new(config(&dir.0), "faux", None, None).unwrap();
    Arc::get_mut(&mut hub4).unwrap().providers.insert("faux".into(), Arc::new(Script::default()) as Arc<dyn Provider>);
    let h = hub4.create_session(&client(&hub4, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "x").await;
    assert!(h.hooks.path().is_none());
    assert!(hub4.get_or_load(&client(&hub4, "default"), &id).await.unwrap().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn session_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    let (hub, _) = hub(&dir, |_| {});
    let h = hub.create_session(&client(&hub, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "x").await;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.sessions()), 0o700);
    assert_eq!(mode(&dir.sessions().join("default")), 0o700);
    assert_eq!(mode(&h.hooks.path().unwrap()), 0o600);
}

async fn wait_pending_approval(app: &Router, sid: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, body) = request(app, "GET", &format!("/v1/sessions/{sid}/approvals"), "test-token", None).await;
            assert_eq!(status, StatusCode::OK);
            if let Some(first) = body["approvals"].as_array().and_then(|a| a.first()) {
                return first.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no pending approval")
}

/// 审批 × 持久化 × 压缩：等待审批时手动压缩返回 409（会话在运行）且审批不受影响；等待中的审批不落盘，
/// 重启后那次工具调用被修复为 interrupted；恢复的会话仍带 profile 的审批闸门和持久化的会话级 toolApproval。
#[tokio::test]
async fn pending_approval_blocks_compaction_and_resume_keeps_approval_gate() {
    let ask_bash = |cfg: &mut Config| {
        eager_compaction(cfg);
        cfg.profiles.get_mut("default").unwrap().tool_approval = Some(serde_json::from_value(json!({"tools": {"bash": "ask"}})).unwrap());
    };
    let dir = TempDir::new();
    let (hub1, _) = hub(&dir, ask_bash);
    let app1 = crate::http::test_router(hub1.clone());
    let (status, view) = request(&app1, "POST", "/v1/sessions", "test-token", Some(json!({"toolApproval": {"tools": {"ls": "ask"}}}))).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!((view["persisted"].clone(), view["pendingApprovals"].clone()), (json!(true), json!([])));
    let sid = view["sessionId"].as_str().unwrap().to_string();
    let bash = r#"/tool bash {"command":"printf resumed"}"#;
    assert_eq!(request(&app1, "POST", &format!("/v1/sessions/{sid}/prompt"), "test-token", Some(json!({"message": bash}))).await.0, StatusCode::ACCEPTED);
    let pending = wait_pending_approval(&app1, &sid).await;
    assert_eq!(pending["tool"], "bash");
    // 压缩不会在审批等待期间运行
    let (status, body) = request(&app1, "POST", &format!("/v1/sessions/{sid}/compact"), "test-token", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (_, view) = request(&app1, "GET", &format!("/v1/sessions/{sid}"), "test-token", None).await;
    assert_eq!((view["isStreaming"].clone(), view["pendingApprovals"][0]["callId"].clone()), (json!(true), pending["callId"].clone()));

    // 模拟崩溃：把等待审批时的会话文件复制到新的会话目录，由新 hub 恢复（原 hub 仍在等待，不会再写这个副本）
    let path = hub1.get(&client(&hub1, "default"), &sid).unwrap().hooks.path().unwrap();
    let dir2 = TempDir::new();
    std::fs::create_dir_all(dir2.sessions().join("default")).unwrap();
    std::fs::copy(&path, dir2.sessions().join("default").join(path.file_name().unwrap())).unwrap();
    let (hub2, _) = hub(&dir2, ask_bash);
    let app2 = crate::http::test_router(hub2.clone());
    let h = hub2.get_or_load(&client(&hub2, "default"), &sid).await.unwrap().expect("rehydrated");
    let Some(Message::ToolResult(r)) = h.agent.messages().await.last().cloned() else { panic!("repaired tool result") };
    assert!(r.is_error);
    assert_eq!(r.tool_call_id, pending["callId"].as_str().unwrap());
    assert!(matches!(&r.content[..], [Content::Text { text }] if text == agent_session::INTERRUPTED_TOOL_TEXT), "{r:?}");
    assert!(h.agent.config.approval.is_some(), "resumed session must get the approval gate");
    assert!(h.pending_approvals().is_empty());
    let (_, view) = request(&app2, "GET", &format!("/v1/sessions/{sid}"), "test-token", None).await;
    assert_eq!((view["persisted"].clone(), view["pendingApprovals"].clone(), view["isStreaming"].clone()), (json!(true), json!([]), json!(false)));

    // profile 策略：bash 仍然需要审批
    request(&app2, "POST", &format!("/v1/sessions/{sid}/prompt"), "test-token", Some(json!({"message": bash}))).await;
    let p = wait_pending_approval(&app2, &sid).await;
    assert_eq!(p["reason"], "tool 'bash' requires approval (tools rule 'bash')");
    let call = p["callId"].as_str().unwrap();
    assert_eq!(request(&app2, "POST", &format!("/v1/sessions/{sid}/approvals/{call}"), "test-token", Some(json!({"decision": "deny"}))).await.0, StatusCode::OK);
    // 会话级策略（随会话持久化）：ls 也需要审批
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.agent.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    request(&app2, "POST", &format!("/v1/sessions/{sid}/prompt"), "test-token", Some(json!({"message": "/tool ls {}"}))).await;
    let p = wait_pending_approval(&app2, &sid).await;
    assert!(p["reason"].as_str().unwrap().starts_with("session: tool 'ls' requires approval"), "{p}");
    hub1.abort_all().await;
    hub2.abort_all().await;
}

fn has_thinking(m: &Message) -> bool {
    matches!(m, Message::Assistant(a) if a.content.iter().any(|c| matches!(c, Content::Thinking { .. } | Content::RedactedThinking { .. })))
}

fn stored_thinking_messages(path: &Path) -> usize {
    file_entries(path).iter().filter(|e| matches!(e, Entry::Message { message, .. } if has_thinking(message))).count()
}

/// 自动压缩在工具循环中途切在助手消息前：保留的助手消息去掉签名 thinking（只剩 tool_use），tool_result 配对完整；
/// JSONL 里的原消息不变，恢复得到与在线会话相同的上下文。
#[tokio::test]
async fn auto_compaction_mid_tool_loop_strips_kept_thinking_and_resume_matches() {
    let dir = TempDir::new();
    let (hub1, script) = hub(&dir, eager_compaction);
    script.tool_thinking.store(true, Ordering::SeqCst);
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "hello").await;
    let c = compactions(&prompt(&h, "/tool ls {}").await);
    // 工具调用前一次、工具结果之后一次
    assert_eq!(c.len(), 4, "{c:?}");
    let sent = script.main_requests().last().unwrap().messages.clone();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[0], cp::summary_message("SUMMARY-2"));
    let Message::Assistant(a) = &sent[1] else { panic!("assistant expected: {sent:?}") };
    assert!(matches!(&a.content[..], [Content::ToolCall(t)] if t.name == "ls"), "{a:?}");
    assert!(matches!(&sent[2], Message::ToolResult(r) if r.tool_call_id == a.tool_calls()[0].id));
    // 摘要之后的上下文里没有任何压缩之前的 thinking
    assert!(!sent.iter().any(has_thinking));
    let context = h.agent.messages().await;
    assert_eq!(&context[..3], &sent[..]);
    // 文件里的原消息保留签名
    let path = h.hooks.path().unwrap();
    assert!(file_entries(&path).iter().any(|e| matches!(e, Entry::Message { message: Message::Assistant(a), .. }
        if a.content.first() == Some(&Content::Thinking { thinking: "tool thinking".into(), signature: Some("sig-tool".into()) }))));
    assert_eq!(Session::open(&path).unwrap().active_messages(), context);
    let id = h.id.clone();
    drop((h, hub1));
    let (hub2, _) = hub(&dir, eager_compaction);
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().unwrap();
    assert_eq!(h.agent.messages().await, context);
}

/// 手动压缩：保留消息去掉 thinking；压缩之后的新消息保留自己的 thinking，直到下一次压缩保留（并去掉）它们；
/// 恢复后发给模型的上下文与在线会话完全相同。
#[tokio::test]
async fn manual_compaction_strips_kept_thinking_new_messages_keep_theirs_and_resume_matches() {
    // 保留最后一个回合：用户消息（"two" / "four"）1 token + 助手（"thinking n" + "reply n"）5 token
    let keep_last_turn = |cfg: &mut Config| {
        cfg.profiles.get_mut("default").unwrap().compaction = Some(crate::compaction::CompactionConfig { enabled: Some(false), keep_recent_tokens: Some(6), ..Default::default() });
    };
    let reply_only = |n: u32| vec![Content::Text { text: format!("reply {n}") }];
    let assistant_content = |m: Option<&Message>| match m {
        Some(Message::Assistant(a)) => a.content.clone(),
        other => panic!("assistant expected: {other:?}"),
    };
    let signed = |n: u32| Content::Thinking { thinking: format!("thinking {n}"), signature: Some(format!("sig-{n}")) };
    let dir = TempDir::new();
    let (hub1, script) = hub(&dir, keep_last_turn);
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "one").await;
    prompt(&h, "two").await;
    assert!(h.compact(None).await.unwrap().compacted);
    let context = h.agent.messages().await;
    assert_eq!(context.len(), 3, "{context:?}");
    assert_eq!((context[0].clone(), first_text(context.get(1))), (cp::summary_message("SUMMARY-1"), "two".to_string()));
    assert_eq!(assistant_content(context.get(2)), reply_only(2));
    // 压缩后的调用：保留消息没有 thinking
    prompt(&h, "three").await;
    let sent = script.main_requests().last().unwrap().messages.clone();
    assert_eq!(sent.len(), 4);
    assert_eq!(assistant_content(sent.get(2)), reply_only(2));
    // 压缩之后产生的消息保留签名 thinking 并原样回放
    prompt(&h, "four").await;
    let sent = script.main_requests().last().unwrap().messages.clone();
    assert_eq!(assistant_content(sent.get(4)), vec![signed(3), Content::Text { text: "reply 3".into() }]);
    // 第二次压缩保留 [four, reply 4]：reply 4 的 thinking 被去掉
    assert!(h.compact(None).await.unwrap().compacted);
    let context = h.agent.messages().await;
    assert_eq!(context.len(), 3, "{context:?}");
    assert_eq!((context[0].clone(), first_text(context.get(1))), (cp::summary_message("SUMMARY-2"), "four".to_string()));
    assert_eq!(assistant_content(context.get(2)), reply_only(4));
    prompt(&h, "five").await;
    let context = h.agent.messages().await;
    assert_eq!(assistant_content(context.get(4)), vec![signed(5), Content::Text { text: "reply 5".into() }]);
    // JSONL 保留所有原始 thinking；重建得到相同的上下文
    let path = h.hooks.path().unwrap();
    assert_eq!(stored_thinking_messages(&path), 5);
    assert_eq!(Session::open(&path).unwrap().active_messages(), context);
    let id = h.id.clone();
    drop((h, hub1));
    let (hub2, script2) = hub(&dir, keep_last_turn);
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().unwrap();
    assert_eq!(h.agent.messages().await, context);
    prompt(&h, "six").await;
    let sent = &script2.main_requests()[0].messages;
    assert_eq!(&sent[..5], &context[..]);
    assert!(!has_thinking(&sent[2]) && has_thinking(&sent[4]));
}

/// 旧版本压缩过的会话（保留消息带签名 thinking，之后每次调用都 400）在恢复时自愈：发给模型的上下文不再带这些块。
#[tokio::test]
async fn rehydrate_heals_sessions_compacted_by_older_versions() {
    let dir = TempDir::new();
    let (hub1, _) = hub(&dir, |_| {});
    let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
    prompt(&h, "one").await;
    prompt(&h, "two").await;
    let (id, path) = (h.id.clone(), h.hooks.path().unwrap());
    drop((h, hub1));
    // 旧版本：压缩条目保留 [two, reply 2（带签名 thinking）]，之后的调用失败
    let mut s = Session::open(&path).unwrap();
    let kept = s.active_context()[2].0.clone().unwrap();
    s.append_compaction("OLD".into(), kept, None, None).unwrap();
    s.append_message(Message::user_text("three")).unwrap();
    s.append_message(Message::Assistant(AssistantMessage::failed("faux", StopReason::Error, "Anthropic HTTP 400: Invalid `signature` in `thinking` block"))).unwrap();
    drop(s);
    let (hub2, script) = hub(&dir, |_| {});
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().unwrap();
    prompt(&h, "four").await;
    let sent = &script.main_requests()[0].messages;
    assert_eq!(sent[0], cp::summary_message("OLD"));
    assert!(matches!(&sent[2], Message::Assistant(a) if a.content == vec![Content::Text { text: "reply 2".into() }]), "{sent:?}");
    assert!(!sent.iter().any(has_thinking));
    // 文件里的原消息不变（加上恢复后新回复的一条）
    assert_eq!(stored_thinking_messages(&path), 3);
    assert_eq!(Session::open(&path).unwrap().active_messages(), h.agent.messages().await);
}

#[tokio::test]
async fn turn_budget_options_survive_rehydration() {
    let dir = TempDir::new();
    let (hub1, _) = hub(&dir, |_| {});
    let me = client(&hub1, "default");
    let req = SessionRequest { max_turns: Some(7), on_max_turns: Some(agent_core::OnMaxTurns::Ask), max_turns_ask_timeout_secs: Some(30), ..Default::default() };
    let h = hub1.create_session(&me, req).unwrap();
    prompt(&h, "hello").await;
    let meta = Session::open(&h.hooks.path().unwrap()).unwrap().meta().clone();
    assert_eq!((meta.max_turns, meta.on_max_turns.as_deref(), meta.max_turns_ask_timeout_secs), (Some(7), Some("ask"), Some(30)));
    let id = h.id.clone();
    drop((h, hub1));
    let (hub2, _) = hub(&dir, |_| {});
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().expect("rehydrated");
    let budget = h.turn_budget();
    assert_eq!((budget.max_turns, budget.on_max_turns, budget.ask_timeout_secs), (7, agent_core::OnMaxTurns::Ask, 30));
}

#[tokio::test]
async fn llm_stream_settings_precedence_persist_and_reach_every_call() {
    let dir = TempDir::new();
    let edit = |cfg: &mut Config| {
        eager_compaction(cfg);
        cfg.providers.entry("faux".into()).or_default().stream_idle_timeout_secs = Some(1000);
        cfg.llm_max_retries = 2;
    };
    let (hub1, script) = hub(&dir, edit);
    let me = client(&hub1, "default");
    // No request/profile override: the provider-level value is the instance default and is not sent per request.
    let plain = hub1.create_session(&me, SessionRequest::default()).unwrap();
    let view = hub1.session_view(&plain);
    assert_eq!((view["streamIdleTimeoutSecs"].clone(), view["llmMaxRetries"].clone()), (json!(1000), json!(2)));
    prompt(&plain, &long("plain")).await;
    assert!(script.seen.lock().unwrap().iter().all(|r| r.stream_idle_timeout.is_none() && r.llm_max_retries == Some(2)));
    script.seen.lock().unwrap().clear();

    // Request > profile: both main and compaction summary calls carry the session override.
    let req = SessionRequest { stream_idle_timeout_secs: Some(120), llm_max_retries: Some(5), ..Default::default() };
    let h = hub1.create_session(&me, req).unwrap();
    prompt(&h, &long("first")).await;
    prompt(&h, &long("second")).await;
    assert!(!script.summary_requests().is_empty(), "compaction ran");
    assert!(script.seen.lock().unwrap().iter().all(|r| r.stream_idle_timeout == Some(Duration::from_secs(120)) && r.llm_max_retries == Some(5)));
    let meta = Session::open(&h.hooks.path().unwrap()).unwrap().meta().clone();
    assert_eq!((meta.stream_idle_timeout_secs, meta.llm_max_retries), (Some(120), Some(5)));
    let id = h.id.clone();
    hub1.abort_all().await;
    drop((h, plain, hub1));

    // The resumed session keeps the values even though the profile changed meanwhile.
    let (hub2, script) = hub(&dir, |cfg| {
        edit(cfg);
        let p = cfg.profiles.get_mut("default").unwrap();
        (p.stream_idle_timeout_secs, p.llm_max_retries) = (Some(900), Some(1));
    });
    let h = hub2.get_or_load(&client(&hub2, "default"), &id).await.unwrap().expect("rehydrated");
    let view = hub2.session_view(&h);
    assert_eq!((view["streamIdleTimeoutSecs"].clone(), view["llmMaxRetries"].clone()), (json!(120), json!(5)));
    prompt(&h, "after resume").await;
    assert_eq!(script.main_requests().last().unwrap().stream_idle_timeout, Some(Duration::from_secs(120)));
    // New sessions use the profile override (profile > provider).
    let fresh = hub2.create_session(&client(&hub2, "default"), SessionRequest::default()).unwrap();
    assert_eq!(hub2.session_view(&fresh)["streamIdleTimeoutSecs"], 900);
    assert_eq!(hub2.session_view(&fresh)["llmMaxRetries"], 1);

    // The routing classifier call carries the override too.
    let classifier = Script::default();
    let _ = crate::routing::classify(&classifier, "m", "task", Some(Duration::from_secs(77))).await;
    let seen = classifier.seen.lock().unwrap();
    assert_eq!((seen.len(), seen[0].stream_idle_timeout), (1, Some(Duration::from_secs(77))));
    assert_eq!(seen[0].system_prompt.as_deref(), Some(crate::routing::ROUTER_SYSTEM_PROMPT));
}

#[tokio::test]
async fn http_validates_and_reports_llm_stream_settings() {
    let dir = TempDir::new();
    let (hub, _) = hub(&dir, |cfg| cfg.profiles.get_mut("default").unwrap().stream_idle_timeout_secs = Some(2400));
    let app = crate::http::test_router(hub.clone());
    for body in [json!({"streamIdleTimeoutSecs": 0}), json!({"streamIdleTimeoutSecs": 7201})] {
        let (status, error) = request(&app, "POST", "/v1/sessions", "test-token", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error["error"].as_str().unwrap().contains("streamIdleTimeoutSecs must be between 1 and 7200 (2 hours)"), "{error}");
    }
    let (status, error) = request(&app, "POST", "/v1/chat", "test-token", Some(json!({"message": "hi", "session": {"streamIdleTimeoutSecs": 0}}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    let (status, error) = request(&app, "POST", "/v1/sessions", "test-token", Some(json!({"llmMaxRetries": 21}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"].as_str().unwrap().contains("llmMaxRetries must be between 0 and 20"), "{error}");
    // Top-level session options get the "put it under session" hint.
    let (status, error) = request(&app, "POST", "/v1/chat", "test-token", Some(json!({"message": "hi", "streamIdleTimeoutSecs": 60}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"].as_str().unwrap().contains(r#"session options go under "session""#), "{error}");
    let (status, view) = request(&app, "POST", "/v1/sessions", "test-token", Some(json!({"streamIdleTimeoutSecs": 7200, "llmMaxRetries": 0}))).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!((view["streamIdleTimeoutSecs"].clone(), view["llmMaxRetries"].clone()), (json!(7200), json!(0)));
    let (_, profiles) = request(&app, "GET", "/v1/profiles", "test-token", None).await;
    let default = profiles["profiles"].as_array().unwrap().iter().find(|p| p["name"] == "default").unwrap().clone();
    assert_eq!((default["streamIdleTimeoutSecs"].clone(), default["llmMaxRetries"].clone()), (json!(2400), json!(3)));
}

/// 删除（保留文件）返回之后，客户端可能马上继续用这个会话。那时旧的 run 必须已经写完最后的消息，
/// 否则恢复出来的会话和它交错写同一个文件，一次工具调用会得到两个结果。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_running_session_waits_for_its_last_messages() {
    let dir = TempDir::new();
    let (hub, _) = hub(&dir, |_| {});
    let owner = client(&hub, "default");
    let h = hub.create_session(&owner, SessionRequest::default()).unwrap();
    start_long_tool(&h).await;
    hub.delete_session(&owner, &h.id, false).await.unwrap().expect("the session exists");
    assert!(!h.agent.is_running(), "the old run may still write to the file");
    assert_eq!(Session::read(&h.hooks.path().unwrap()).unwrap().active_messages(), h.agent.messages().await);
}

/// 创建、对话、立即删除是脚本最常见的用法：这样的会话不能在上报器里永久留下订阅。删除时正在手动压缩、还有消息排队也一样。
#[tokio::test]
async fn deleting_a_session_right_after_its_run_ends_its_issue_subscription() {
    use crate::{config::ResolvedTarget, issues::IssueScope, webhook::WebhookTarget};
    for compacting in [false, true] {
        let dir = TempDir::new();
        let (hub, _) = hub(&dir, |cfg| {
            cfg.alerts.dedup_window_secs = 0;
            let target = WebhookTarget { url: "http://127.0.0.1:9/hook".into(), secret: None };
            cfg.clients[0].resolved_webhooks = vec![ResolvedTarget { target, events: Some(vec!["issues".into()]), min_severity: None }];
        });
        let owner = client(&hub, "default");
        let h = hub.create_session(&owner, SessionRequest::default()).unwrap();
        prompt(&h, "hi").await;
        let compaction = compacting.then(|| (h.clone(), h.pause().unwrap()));
        if compacting {
            h.submit("queued".into(), None);
        }
        let scope = IssueScope { client: Some(owner.name.clone()), session_id: Some(h.id.clone()), ..Default::default() };
        assert_eq!(hub.issues.subscription_targets(&scope).len(), 1);
        let id = h.id.clone();
        drop(h);
        hub.delete_session(&owner, &id, false).await.unwrap().expect("the session exists");
        if let Some((h, compaction)) = compaction {
            h.resume(compaction);
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(hub.issues.subscription_targets(&scope).len(), 0, "compacting={compacting}");
    }
}
