//! 一个卡住的路径（macOS TCC、失联的网络盘）只能让访问它的那个请求失败，不能冻结整个 daemon。
use crate::hub::{tests::capture_all, Hub, SessionHandle, SessionRequest};
use crate::sessions_tests::{client, hub, prompt, request, start_long_tool, Script, TempDir};
use crate::store::Store;
use crate::workdir::hang::Hang;
use agent_ai::{AssistantMessage, Content, Message, StopReason};
use agent_session::{Entry, Session};
use axum::{http::StatusCode, Router};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

/// 测试里的 `fs_timeout`：健康的操作在很慢的机器上也不会超过。
const LIMIT: Duration = Duration::from_millis(500);
/// 健康请求的完成期限：远小于 [`GIVE_UP`]，被卡住时一定会超过。
const PROMPT: Duration = Duration::from_secs(5);
/// 卡住的操作最终会自行放行，这样实现有误时测试是失败而不是永久挂起。
pub(crate) const GIVE_UP: Duration = Duration::from_secs(15);
const TOKEN: &str = "test-token";

struct Daemon {
    dir: TempDir,
    hub: Arc<Hub>,
    script: Arc<Script>,
    app: Router,
    hung_dir: PathBuf,
}

impl Daemon {
    fn start(dir: TempDir) -> Self {
        Self::with(dir, |hub, _| hub.fs_timeout = LIMIT)
    }

    fn with(dir: TempDir, setup: impl FnOnce(&mut Hub, &TempDir)) -> Self {
        let hung_dir = dir.0.join("hung");
        std::fs::create_dir_all(&hung_dir).unwrap();
        // 会话保存的是规范路径（macOS 的 /var 是符号链接）
        let hung_dir = std::fs::canonicalize(hung_dir).unwrap();
        let (mut hub, script) = hub(&dir, |_| {});
        setup(Arc::get_mut(&mut hub).unwrap(), &dir);
        Self { app: crate::http::test_router(hub.clone()), hub, script, hung_dir, dir }
    }

    fn create(&self) -> Arc<SessionHandle> {
        self.hub.create_session(&client(&self.hub, "default"), SessionRequest::default()).unwrap()
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        request(&self.app, method, path, TOKEN, body).await
    }

    fn spawn_call(&self, method: &'static str, path: String, body: Option<Value>) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let app = self.app.clone();
        tokio::spawn(async move { request(&app, method, &path, TOKEN, body).await })
    }

    /// 发出请求，客户端在它第一次等待时断开。
    async fn call_and_disconnect(&self, method: &str, path: &str) {
        assert!(futures::poll!(std::pin::pin!(self.call(method, path, None))).is_pending(), "{method} {path} did not wait");
    }

    /// 重启后会恢复的任务。原目录仍被这个 daemon 锁住，用副本模拟重启。
    fn recovered_tasks(&self) -> Vec<String> {
        let restarted = self.dir.0.join("restarted");
        std::fs::create_dir(&restarted).unwrap();
        std::fs::copy(self.dir.0.join("state/tasks.jsonl"), restarted.join("tasks.jsonl")).unwrap();
        let store = Store::open(&restarted, Duration::from_secs(60)).unwrap();
        let tasks = store.tasks.lock().unwrap();
        tasks.keys().cloned().collect()
    }

    fn session_files(&self) -> usize {
        agent_session::list_files(&self.dir.sessions().join("default")).len()
    }

    /// 其它会话的创建、查询、列表与提交都不受影响。
    async fn assert_responsive(&self, existing: &str) {
        let started = Instant::now();
        for (method, path, body) in [
            ("POST", "/v1/sessions".to_string(), Some(json!({}))),
            ("GET", "/v1/sessions".into(), None),
            ("GET", format!("/v1/sessions/{existing}"), None),
            ("POST", format!("/v1/sessions/{existing}/prompt"), Some(json!({"message": "hi"}))),
        ] {
            let (status, body) = self.call(method, &path, body).await;
            assert!(status.is_success(), "{method} {path}: {status} {body}");
            assert!(started.elapsed() < PROMPT, "{method} {path} was blocked by an unrelated hung path");
        }
    }
}

fn assert_unavailable((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["error"].as_str().unwrap().starts_with("filesystem "), "{body}");
}

/// 另起线程执行 `hold(wait)`：`hold` 占住某个资源（文件锁、journal 锁）后调用 `wait`，模拟迟迟不返回的磁盘写入。
/// 返回时资源已被占住；丢弃返回值或 [`GIVE_UP`] 之后放行。
pub(crate) fn stall(hold: impl FnOnce(&dyn Fn()) + Send + 'static) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    let (held, is_held) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        hold(&|| {
            held.send(()).unwrap();
            let _ = released.recv_timeout(GIVE_UP);
        })
    });
    is_held.recv().unwrap();
    release
}

/// 让读写 `path` 真的卡在 `open()` 里：换成一个符号链接，指向没有对端的 FIFO。丢弃返回值或 [`GIVE_UP`] 之后放行。
/// FIFO 在单独的目录里，测试目录先被删除时仍然能放行。
pub(crate) fn hang_file(path: &Path) -> mpsc::Sender<()> {
    use std::os::unix::ffi::OsStrExt;
    let dir = TempDir::new();
    let fifo = dir.0.join("fifo");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: name 是以 NUL 结尾的合法路径。
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
    let _ = std::fs::remove_file(path);
    std::os::unix::fs::symlink(&fifo, path).unwrap();
    let (link, (release, released)) = (path.to_owned(), mpsc::channel::<()>());
    std::thread::spawn(move || {
        let _ = released.recv_timeout(GIVE_UP);
        let _ = std::fs::remove_file(link);
        // 对端打开后很快关闭时，macOS 会让刚被唤醒的 open() 继续睡，所以多试几轮
        for _ in 0..30 {
            let peer = std::fs::File::options().read(true).write(true).open(&fifo);
            std::thread::sleep(Duration::from_millis(80));
            drop(peer);
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(dir);
    });
    release
}

pub(crate) async fn eventually(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let started = Instant::now();
    while !done().await {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hung_cwd_fails_only_the_request_that_uses_it() {
    let d = Daemon::start(TempDir::new());
    let existing = d.create();
    let hang = Hang::on(&d.hung_dir);
    let create = || d.spawn_call("POST", "/v1/sessions".into(), Some(json!({"cwd": d.hung_dir})));
    // 比 worker 多：旧实现里每个请求占住一个 worker，daemon 不再响应
    let stuck: Vec<_> = (0..4).map(|_| create()).collect();
    hang.entered().await;
    d.assert_responsive(&existing.id).await;
    for call in stuck {
        assert_unavailable(call.await.unwrap());
    }
    assert_unavailable(create().await.unwrap());

    drop(hang);
    eventually("the recovered path stayed unusable", async || create().await.unwrap().0 == StatusCode::CREATED).await;
    // 被放弃的创建不留下会话，也不留下孤儿 JSONL
    eventually("abandoned requests left session files behind", async || d.session_files() == d.hub.sessions.lock().unwrap().len()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hung_cwd_assertion_does_not_submit_or_block() {
    let d = Daemon::start(TempDir::new());
    let (target, other) = (d.create(), d.create());
    let hang = Hang::on(&d.hung_dir);
    let stuck = [
        d.spawn_call("POST", format!("/v1/sessions/{}/prompt", target.id), Some(json!({"message": "hi", "cwd": d.hung_dir}))),
        d.spawn_call("POST", "/v1/chat".into(), Some(json!({"message": "hi", "sessionId": target.id, "cwd": d.hung_dir}))),
        d.spawn_call("POST", "/v1/chat".into(), Some(json!({"message": "hi", "cwd": d.hung_dir}))),
    ];
    hang.entered().await;
    d.assert_responsive(&other.id).await;
    for call in stuck {
        assert_unavailable(call.await.unwrap());
    }
    assert!(target.agent.messages().await.is_empty());
}

/// 重启前创建、cwd 在 `hung_dir` 里的会话；返回它的 id 和目录，供“重启后”的 daemon 使用。
fn session_on_hung_dir() -> (String, TempDir) {
    let d = Daemon::start(TempDir::new());
    let req = SessionRequest { cwd: Some(d.hung_dir.clone()), ..Default::default() };
    let id = d.hub.create_session(&client(&d.hub, "default"), req).unwrap().id.clone();
    (id, d.dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_a_session_on_a_hung_path_does_not_block_others() {
    let (id, dir) = session_on_hung_dir();
    let d = Daemon::start(dir);
    let existing = d.create();
    let hang = Hang::on(&d.hung_dir);
    let stuck: Vec<_> = (0..4).map(|_| d.spawn_call("GET", format!("/v1/sessions/{id}"), None)).collect();
    hang.entered().await;
    d.assert_responsive(&existing.id).await;
    for call in stuck {
        assert_unavailable(call.await.unwrap());
    }
    drop(hang);
    eventually("the session stayed unavailable after its path recovered", async || d.call("GET", &format!("/v1/sessions/{id}"), None).await.0 == StatusCode::OK).await;
}

/// 恢复超时、客户端已经得到 503：路径恢复之后，这个会话不会再悄悄进入内存、占用会话名额。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_restore_does_not_load_the_session() {
    let (id, dir) = session_on_hung_dir();
    let d = Daemon::start(dir);
    let hang = Hang::on(&d.hung_dir);
    assert_unavailable(d.call("GET", &format!("/v1/sessions/{id}"), None).await);
    drop(hang);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(d.hub.sessions.lock().unwrap().is_empty());
}

/// 新会话卡在工作区的某个文件上（例如还没下载的 iCloud 文件）：同一工作区里已有的会话照常执行命令。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_creation_does_not_disable_the_workspace_for_running_sessions() {
    let d = Daemon::start(TempDir::new());
    let in_workspace = SessionRequest { cwd: Some(d.hung_dir.clone()), ..Default::default() };
    let existing = d.hub.create_session(&client(&d.hub, "default"), in_workspace).unwrap();
    let _hang = Hang::on(&d.hung_dir);
    assert_unavailable(d.call("POST", "/v1/sessions", Some(json!({"cwd": d.hung_dir}))).await);
    prompt(&existing, r#"/tool bash {"command": "echo works"}"#).await;
    let result = existing.agent.messages().await.into_iter().find_map(|m| if let Message::ToolResult(r) = m { Some(r) } else { None }).unwrap();
    assert!(!result.is_error, "{:?}", result.content);
}

/// 恢复到一半时被 purge：文件删除之后，这个会话不能再出现在内存里。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purging_a_session_while_it_is_being_restored_removes_it() {
    let (id, dir) = session_on_hung_dir();
    let d = Daemon::with(dir, |hub, _| hub.fs_timeout = GIVE_UP);
    let path = format!("/v1/sessions/{id}");
    let hang = Hang::on(&d.hung_dir);
    let restore = d.spawn_call("GET", path.clone(), None);
    hang.entered().await;
    let purge = d.spawn_call("DELETE", format!("{path}?purge=true"), None);
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(hang);
    assert_eq!(restore.await.unwrap().0, StatusCode::OK);
    let (status, body) = purge.await.unwrap();
    assert_eq!((status, &body["purged"]), (StatusCode::OK, &json!(true)));
    assert_eq!(d.call("GET", &path, None).await.0, StatusCode::NOT_FOUND, "the purged session came back");
    assert_eq!(d.session_files(), 0);
}

/// 会话文件卡住：运行只等一次时限，之后照常继续和结束，改参数、中止都有答复；文件恢复后，补写的消息完整且顺序不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_session_file_neither_stops_the_run_nor_loses_messages() {
    let d = Daemon::start(TempDir::new());
    let h = d.create();
    let path = format!("/v1/sessions/{}", h.id);
    let stalled = h.hooks.stall_writes();
    let started = Instant::now();
    prompt(&h, "first").await;
    // 第二次运行停在模型调用上
    *d.script.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    h.submit("second".into(), None);
    assert_eq!(d.call("PATCH", &path, Some(json!({"reasoningEffort": "low"}))).await.0, StatusCode::OK);
    assert_eq!(d.call("POST", &format!("{path}/abort"), None).await.0, StatusCode::OK);
    eventually("the aborted run did not end", async || !h.agent.is_running()).await;
    assert!(started.elapsed() < PROMPT, "every write waited for the hung file again");
    eventually("the failure was not reported", async || d.hub.issues.recent(None, 0, 100).iter().any(|i| i.kind == "session_persist_failed")).await;

    drop(stalled);
    let (file, expected) = (h.hooks.path().unwrap(), h.agent.messages().await);
    assert_eq!(expected.len(), 4, "{expected:?}");
    eventually("messages are missing from the file", async || Session::read(&file).unwrap().active_messages() == expected).await;
}

/// 运行一次，但写入都没能开始（例如整个卷被判定为卡住）：消息只在内存里，之后也没有新消息来触发补写。
/// 丢弃返回值后文件恢复。
async fn run_without_saving(h: &Arc<SessionHandle>) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    agent_core::blocking::run(&session_key(h), Duration::from_millis(20), move |_| released.recv().is_ok()).await.unwrap_err();
    prompt(h, "hi").await;
    release
}

fn session_key(h: &SessionHandle) -> PathBuf {
    h.hooks.path().unwrap().with_file_name(&h.id)
}

fn tomorrow() -> Instant {
    Instant::now() + Duration::from_secs(24 * 3600)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_session_stays_in_memory_until_its_messages_are_saved() {
    let d = Daemon::start(TempDir::new());
    let h = d.create();
    let hung = run_without_saving(&h).await;
    assert_eq!(d.hub.evict_idle(tomorrow()), 0, "the messages are gone");

    drop(hung);
    eventually("the session was never saved and evicted", async || d.hub.evict_idle(tomorrow()) == 1).await;
    assert_eq!(Session::read(&h.hooks.path().unwrap()).unwrap().active_messages(), h.agent.messages().await);
}

/// 之后写会话文件都会出错：它变成了一个目录。
fn break_session_file(h: &SessionHandle) -> PathBuf {
    let file = h.hooks.path().unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    file
}

/// 写入出错（而不是卡住）的文件可能永远不会恢复：会话照常离开内存，不能越积越多；但丢了消息要留下日志。
/// 日志按线程截取，所以用单线程 runtime。
#[tokio::test]
async fn a_session_with_an_unwritable_file_leaves_memory_and_its_loss_is_logged() {
    for (how, lost) in [("idle", 2), ("delete", 2), ("delete while a tool runs", 1), ("shutdown", 2)] {
        let d = Daemon::start(TempDir::new());
        let h = d.create();
        if how == "delete while a tool runs" {
            start_long_tool(&h).await;
            break_session_file(&h);
        } else {
            break_session_file(&h);
            prompt(&h, "hi").await;
        }
        let (logs, _guard) = capture_all();
        match how {
            "idle" => assert_eq!(d.hub.evict_idle(tomorrow()), 1),
            "shutdown" => d.hub.abort_all().await,
            _ => assert_eq!(d.call("DELETE", &format!("/v1/sessions/{}", h.id), None).await.0, StatusCode::OK),
        }
        let logs = logs.0.lock().unwrap().join("\n");
        assert!(logs.contains(&format!("unsaved={lost}")), "{how}: {logs}");
    }
}

/// 客户端不等 DELETE 返回就断开时，会话已经离开内存：丢了消息、或者文件没能清除，只有日志会提到。
#[tokio::test]
async fn failures_are_logged_even_if_the_client_disconnects_during_the_delete() {
    for (query, expected) in [("", "unsaved=1"), ("?purge=true", "session purge failed")] {
        let d = Daemon::start(TempDir::new());
        let h = d.create();
        start_long_tool(&h).await;
        break_session_file(&h);
        let (logs, _guard) = capture_all();
        d.call_and_disconnect("DELETE", &format!("/v1/sessions/{}{query}", h.id)).await;
        eventually(&format!("not logged: {expected}"), async || logs.0.lock().unwrap().iter().any(|line| line.contains(expected))).await;
    }
}

/// 清除要等同一个文件上更早的操作结束，客户端可能在此之前就断开了。
#[tokio::test]
async fn a_purge_is_completed_even_if_the_client_disconnects() {
    let d = Daemon::with(TempDir::new(), |hub, _| hub.fs_timeout = GIVE_UP);
    let h = d.create();
    let (file, key) = (h.hooks.path().unwrap(), session_key(&h));
    let (release, released) = mpsc::channel::<()>();
    let _earlier = tokio::spawn(async move { agent_core::blocking::run_exclusive(&key, GIVE_UP, move |_| released.recv().is_err()).await });
    // 单线程 runtime：让它先占住这个文件
    tokio::task::yield_now().await;
    d.call_and_disconnect("DELETE", &format!("/v1/sessions/{}?purge=true", h.id)).await;
    drop(release);
    eventually("the session file was not purged", async || !file.exists()).await;
}

/// 出过错的文件后来卡住（或者所在的卷卡住，写入没能开始）：它还有希望恢复，会话要留在内存里。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_file_that_hangs_after_an_error_keeps_the_session_in_memory() {
    for write_starts in [true, false] {
        let d = Daemon::start(TempDir::new());
        let h = d.create();
        let file = break_session_file(&h);
        prompt(&h, "failed").await;
        let _hung = if write_starts {
            std::fs::remove_dir(&file).unwrap();
            let hung = hang_file(&file);
            prompt(&h, "stuck").await;
            hung
        } else {
            run_without_saving(&h).await
        };
        assert_eq!(d.hub.evict_idle(tomorrow()), 0, "write_starts={write_starts}");
    }
}

/// 关机时会话文件卡住，直到宽限时间用完：issue 汇总和 webhook 照常发送，丢失的消息要留下日志。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_hung_during_shutdown_neither_delays_deliveries_nor_hides_the_loss() {
    let d = Daemon::with(TempDir::new(), |hub, _| {
        hub.fs_timeout = GIVE_UP;
        hub.config.shutdown_grace_secs = 1;
    });
    let h = d.create();
    let file = break_session_file(&h);
    prompt(&h, "hi").await;
    // 两条消息都没写进去：第二次上报进入去重窗口，等着随汇总发出
    eventually("the repeated issue was not aggregated", async || d.hub.issues.pending_summaries() > 0).await;
    std::fs::remove_dir(&file).unwrap();
    let _hung = hang_file(&file);
    let (logs, _guard) = capture_all();
    d.hub.abort_all().await;
    assert_eq!(d.hub.issues.pending_summaries(), 0);
    let logs = logs.0.lock().unwrap().join("\n");
    assert!(logs.contains("unsaved=2"), "{logs}");
}

/// 关机时一个 run 还卡在自己的会话文件上：其它会话照常补写，issue 汇总照常发送。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_stuck_during_shutdown_does_not_use_up_the_time_of_others() {
    let d = Daemon::with(TempDir::new(), |hub, _| {
        hub.fs_timeout = GIVE_UP;
        hub.config.shutdown_grace_secs = 4;
    });
    let healthy = d.create();
    drop(run_without_saving(&healthy).await);
    eventually("the file did not recover", async || agent_core::blocking::run(&session_key(&healthy), LIMIT, |_| ()).await.is_ok()).await;
    eventually("the repeated issue was not aggregated", async || d.hub.issues.pending_summaries() > 0).await;
    let stuck = d.create();
    let _hung = hang_file(&stuck.hooks.path().unwrap());
    stuck.submit("hi".into(), None);
    d.hub.abort_all().await;
    assert!(stuck.agent.is_running(), "the run was not stuck");
    assert_eq!(Session::read(&healthy.hooks.path().unwrap()).unwrap().active_messages(), healthy.agent.messages().await);
    assert_eq!(d.hub.issues.pending_summaries(), 0);
}

/// 会话离开内存之后没有别人会补写它的消息。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_are_saved_before_the_session_leaves_memory() {
    for how in ["delete", "shutdown"] {
        let d = Daemon::start(TempDir::new());
        let h = d.create();
        drop(run_without_saving(&h).await);
        eventually("the file did not recover", async || agent_core::blocking::run(&session_key(&h), LIMIT, |_| ()).await.is_ok()).await;
        match how {
            "delete" => assert_eq!(d.call("DELETE", &format!("/v1/sessions/{}", h.id), None).await.0, StatusCode::OK),
            _ => d.hub.abort_all().await,
        }
        assert_eq!(Session::read(&h.hooks.path().unwrap()).unwrap().active_messages(), h.agent.messages().await, "{how}");
    }
}

/// 会话已从内存删除，它的一次写入却还卡着：在那次写入返回之前不能恢复或清除，否则两个写入者会交错写同一个文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_not_restored_while_an_old_write_is_stuck() {
    let d = Daemon::start(TempDir::new());
    let h = d.create();
    let path = format!("/v1/sessions/{}", h.id);
    let stalled = h.hooks.stall_writes();
    prompt(&h, "hi").await;
    let expected = json!(h.agent.messages().await);
    assert_eq!(d.call("DELETE", &path, None).await.0, StatusCode::OK);
    assert_unavailable(d.call("GET", &path, None).await);
    assert_unavailable(d.call("DELETE", &format!("{path}?purge=true"), None).await);

    drop(stalled);
    eventually("the session stayed unavailable after its file recovered", async || d.call("GET", &path, None).await.0 == StatusCode::OK).await;
    assert_eq!(d.call("GET", &format!("{path}/messages"), None).await.1["messages"], expected);
}

/// 会话目录所在的卷卡住时，只有正在写盘的会话停下来；它们仍然可以查询和删除。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hung_session_files_do_not_block_other_sessions() {
    let d = Daemon::with(TempDir::new(), |hub, _| hub.fs_timeout = GIVE_UP);
    // 比 worker 多：旧实现里每个写盘的会话占住一个 worker
    let (healthy, hung) = (d.create(), [d.create(), d.create(), d.create()]);
    let _hangs = hung.each_ref().map(|h| hang_file(&h.hooks.path().unwrap()));
    let started = Instant::now();
    for h in &hung {
        h.submit("hi".into(), None);
    }
    prompt(&healthy, "hi").await;
    assert!(started.elapsed() < PROMPT, "a run was blocked by unrelated hung session files");
    d.assert_responsive(&healthy.id).await;
    let started = Instant::now();
    futures::future::join_all(hung.iter().map(async |h| {
        let path = format!("/v1/sessions/{}", h.id);
        let (status, view) = d.call("GET", &path, None).await;
        assert_eq!((status, &view["isStreaming"]), (StatusCode::OK, &json!(true)));
        assert_eq!(d.call("DELETE", &path, None).await.0, StatusCode::OK);
    }))
    .await;
    assert!(started.elapsed() < PROMPT, "a request waited for a hung session file");
}

/// 列表读不到磁盘上的会话时必须报错，不能让调用方以为只有内存里的那些。
#[tokio::test]
async fn listing_reports_an_unresponsive_session_directory() {
    let d = Daemon::with(TempDir::new(), |hub, _| hub.fs_timeout = Duration::ZERO);
    d.create();
    let dir = d.dir.sessions().join("default");
    for _ in 0..200 {
        Session::create(&dir, "default").unwrap();
    }
    assert_unavailable(d.call("GET", "/v1/sessions", None).await);
}

/// 用量报表要读取历史文件：读不动的时候只有这个请求失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hung_usage_history_fails_only_the_usage_request() {
    let d = Daemon::start(TempDir::new());
    let existing = d.create();
    let history = d.hub.config.data_dir().join(crate::usage::USAGE_DIR);
    std::fs::create_dir_all(&history).unwrap();
    let _hang = hang_file(&history.join("2026-12-01.jsonl"));
    let started = Instant::now();
    let stuck: Vec<_> = (0..3).map(|_| d.spawn_call("GET", "/v1/usage?since=2026-12-01".into(), None)).collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    d.assert_responsive(&existing.id).await;
    assert!(started.elapsed() < PROMPT, "blocked by an unrelated usage report");
    for call in stuck {
        assert_unavailable(call.await.unwrap());
    }
}

fn persistent_tasks(hub: &mut Hub, dir: &TempDir) {
    hub.store = Store::open(&dir.0.join("state"), Duration::from_secs(60)).unwrap();
}

fn async_chat(session: &SessionHandle) -> Option<Value> {
    Some(json!({"message": "hi", "async": true, "sessionId": session.id}))
}

/// 写 journal 期间会话被删除：任务没有被接受，重启后也不能当作“中断的任务”上报。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_of_a_session_deleted_during_submission_is_not_recovered() {
    let d = Daemon::with(TempDir::new(), persistent_tasks);
    let session = d.create();
    let stalled = d.hub.store.stall_task_journal();
    let submit = d.spawn_call("POST", "/v1/chat".into(), async_chat(&session));
    eventually("the task was not submitted", async || d.hub.store.is_saving_new_task()).await;
    assert_eq!(d.call("DELETE", &format!("/v1/sessions/{}", session.id), None).await.0, StatusCode::OK);
    drop(stalled);
    assert_eq!(submit.await.unwrap().0, StatusCode::NOT_FOUND);
    assert_eq!(d.recovered_tasks(), Vec::<String>::new());
}

/// journal 卡住：新任务在时限内被拒绝，不会启动运行；迟到的写入也不能让重启后的 daemon 看到这个任务。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_task_journal_rejects_new_tasks_in_time() {
    let d = Daemon::with(TempDir::new(), |hub, dir| {
        persistent_tasks(hub, dir);
        hub.fs_timeout = LIMIT;
    });
    let session = d.create();
    let stalled = d.hub.store.stall_task_journal();
    let started = Instant::now();
    for _ in 0..3 {
        assert_unavailable(d.call("POST", "/v1/chat", async_chat(&session)).await);
    }
    assert!(started.elapsed() < PROMPT, "waited for the hung journal");
    assert!(session.agent.messages().await.is_empty());
    drop(stalled);
    let mut accepted = Value::Null;
    eventually("tasks stayed unavailable after the journal recovered", async || {
        let (status, body) = d.call("POST", "/v1/chat", async_chat(&session)).await;
        accepted = body;
        status == StatusCode::ACCEPTED
    })
    .await;
    assert_eq!(d.recovered_tasks(), [accepted["taskId"].as_str().unwrap()]);
}

/// 写 journal 出错（例如磁盘已满）是服务端的问题：会话还在，不能回答 404，也要让运维看到。
#[tokio::test]
async fn a_task_that_cannot_be_saved_is_rejected_as_a_server_error() {
    let d = Daemon::with(TempDir::new(), persistent_tasks);
    let session = d.create();
    d.hub.store.break_task_journal();
    let (status, body) = d.call("POST", "/v1/chat", async_chat(&session)).await;
    assert_eq!((status, &body), (StatusCode::INTERNAL_SERVER_ERROR, &json!({"error": "task could not be saved"})));
    assert!(session.agent.messages().await.is_empty());
    eventually("the failure was not reported", async || d.hub.issues.recent(None, 0, 100).iter().any(|issue| issue.kind == "store_write_failed")).await;
}

/// 异步任务先落盘再返回：写盘慢的时候只有它自己等待。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_task_journal_does_not_block_other_requests() {
    let d = Daemon::with(TempDir::new(), persistent_tasks);
    let (first, second, other) = (d.create(), d.create(), d.create());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *d.script.gate.lock().unwrap() = Some(gate.clone());
    let (status, running) = d.call("POST", "/v1/chat", async_chat(&first)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{running}");
    let status_url = running["statusUrl"].as_str().unwrap();

    let stalled = d.hub.store.stall_task_journal();
    let started = Instant::now();
    // 一个任务正在结束，另一个正在提交，都要写 journal
    gate.add_permits(100);
    let submit = d.spawn_call("POST", "/v1/chat".into(), async_chat(&second));
    eventually("the second task was not submitted", async || d.hub.store.is_saving_new_task()).await;
    d.assert_responsive(&other.id).await;
    assert_eq!(d.call("GET", status_url, None).await.0, StatusCode::OK);
    assert!(started.elapsed() < PROMPT, "unrelated requests waited for the task journal");
    assert!(!submit.is_finished(), "the task was accepted before it was durable");

    drop(stalled);
    assert_eq!(submit.await.unwrap().0, StatusCode::ACCEPTED);
    eventually("the first task did not finish", async || d.call("GET", status_url, None).await.1["status"] == "succeeded").await;
}

/// 文件系统操作移出 map 锁之后，会话上限仍然精确，被拒绝的请求不留文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creation_never_exceeds_the_session_cap() {
    let dir = TempDir::new();
    let (hub, _) = hub(&dir, |cfg| cfg.max_sessions_per_client = 3);
    let app = crate::http::test_router(hub.clone());
    let calls: Vec<_> = (0..24)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { request(&app, "POST", "/v1/sessions", TOKEN, Some(json!({}))).await.0 })
        })
        .collect();
    let mut created = 0;
    for call in calls {
        match call.await.unwrap() {
            StatusCode::CREATED => created += 1,
            status => assert_eq!(status, StatusCode::TOO_MANY_REQUESTS),
        }
    }
    assert_eq!((created, hub.sessions.lock().unwrap().len()), (3, 3));
    assert_eq!(agent_session::list_files(&dir.sessions().join("default")).len(), 3);
}

/// 重启后客户端往往同时重连（`GET /events` 与 `POST /prompt`）：同一会话只能恢复一次，
/// 中断的工具调用只补一条结果，否则文件里重复的 tool_result 会让 provider 拒绝整段历史。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_resume_repairs_an_interrupted_tool_call_once() {
    for _ in 0..10 {
        let dir = TempDir::new();
        let (hub1, _) = hub(&dir, |_| {});
        let h = hub1.create_session(&client(&hub1, "default"), SessionRequest::default()).unwrap();
        let (id, path) = (h.id.clone(), h.hooks.path().unwrap());
        drop((h, hub1));
        let mut file = Session::open(&path).unwrap();
        file.append_message(Message::user_text("run it")).unwrap();
        let mut call = AssistantMessage::empty("faux");
        call.content.push(Content::ToolCall(agent_ai::ToolCall { id: "call-1".into(), name: "bash".into(), arguments: json!({"command": "sleep 100"}) }));
        call.stop_reason = StopReason::ToolUse;
        file.append_message(Message::Assistant(call)).unwrap();
        drop(file);

        let (hub2, _) = hub(&dir, |_| {});
        let loads: Vec<_> = (0..8)
            .map(|_| {
                let (hub, caller, id) = (hub2.clone(), client(&hub2, "default"), id.clone());
                tokio::spawn(async move { hub.get_or_load(&caller, &id).await.unwrap().unwrap() })
            })
            .collect();
        let mut handles = vec![];
        for load in loads {
            handles.push(load.await.unwrap());
        }
        assert!(handles.iter().all(|h| Arc::ptr_eq(h, &handles[0])));
        let repairs = Session::read(&path).unwrap().entries().iter().filter(|e| matches!(e, Entry::Message { message: Message::ToolResult(_), .. })).count();
        assert_eq!(repairs, 1, "the interrupted tool call was answered {repairs} times");
    }
}
