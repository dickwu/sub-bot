//! 文件工具遇到卡住的系统调用（macOS TCC、失联的网络盘）时必须能超时、能中止。
//! 用没有对端的 FIFO 制造真实的卡死：`open()` 会一直阻塞在内核里，与被 TCC 拦住的路径表现相同。
use super::{fs::*, search::*};
use agent_core::{AgentTool, ToolResult};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// 工作区里的一个符号链接，指向没有对端的 FIFO。Drop 时放行仍卡在 `open()` 里的线程，否则测试 runtime 无法退出。
struct HungFile {
    link: PathBuf,
    fifo_dir: Option<tempfile::TempDir>,
}

impl HungFile {
    fn create(link: PathBuf) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: name 是以 NUL 结尾的合法路径。
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
        std::os::unix::fs::symlink(fifo, &link).unwrap();
        Self { link, fifo_dir: Some(dir) }
    }

    /// 放行：之后再打开该路径得到 ENOENT；已经卡住的读者读到 `content`。
    /// 内核唤醒 open() 之后对端若已关闭，macOS 会让它继续睡，所以在后台多试几轮，而不是赌一次调度。
    fn release(&mut self, content: &'static str) {
        let Some(dir) = self.fifo_dir.take() else { return };
        std::fs::remove_file(&self.link).unwrap();
        std::thread::spawn(move || {
            for _ in 0..30 {
                if let Ok(mut peer) = std::fs::OpenOptions::new().read(true).write(true).open(dir.path().join("fifo")) {
                    let _ = peer.write_all(content.as_bytes());
                    std::thread::sleep(Duration::from_millis(80));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
    }

    /// 让第一个读者读到 `content`；之后“打开写入”仍然卡住。
    /// `content` 要大于管道容量，这样写完时读者一定已经在读了（见 [`Self::release`] 说的 macOS 行为）。
    fn serve_once(&self, content: String) {
        let fifo = self.link.clone();
        std::thread::spawn(move || std::fs::OpenOptions::new().write(true).open(fifo).unwrap().write_all(content.as_bytes()).unwrap());
    }

    /// 放行卡在“打开写入”里的线程，返回它们之后写进来的内容。
    fn late_writes(&mut self) -> String {
        let dir = self.fifo_dir.take().unwrap();
        let mut peer = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(dir.path().join("fifo")).unwrap();
        let mut written = vec![];
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(10));
            // 没有写者时是 EOF，有写者但还没有数据时是 WouldBlock；已读到的内容都留在 written 里
            let _ = peer.read_to_end(&mut written);
        }
        String::from_utf8(written).unwrap()
    }
}

impl Drop for HungFile {
    fn drop(&mut self) {
        self.release("");
    }
}

/// 启动一次会卡住的工具调用，稍后中止，返回调用结果；没有卡住的调用在中止之前就已经结束，得到的不是 aborted。
async fn abort_stuck_call(tool: impl AgentTool + 'static, args: Value) -> anyhow::Result<ToolResult> {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let call = tokio::spawn(async move { tool.execute("1", args, token, Arc::new(|_| {})).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), call).await.expect("aborted call kept waiting for the stuck system call").unwrap()
}

/// `[aborted]` 与 bash 的输出一致，agentd 据此把失败归类为 `tool_aborted`。
fn assert_aborted(result: anyhow::Result<ToolResult>) {
    let error = result.unwrap_err().to_string();
    assert!(error.starts_with("[aborted]"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stuck_read_can_be_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let _hung = HungFile::create(dir.path().join("f"));
    assert_aborted(abort_stuck_call(ReadTool { root: dir.path().to_owned(), timeout: agent_core::blocking::FS_TIMEOUT }, json!({"path": "f"})).await);
}

/// 模型已被告知失败的 write / edit，之后路径恢复时不能再悄悄改文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_write_does_not_write_after_the_path_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let mut hung = HungFile::create(dir.path().join("f"));
    assert_aborted(abort_stuck_call(WriteTool { root: dir.path().to_owned(), timeout: agent_core::blocking::FS_TIMEOUT }, json!({"path": "f", "content": "x"})).await);
    assert_eq!(hung.late_writes(), "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_aborted_while_saving_does_not_write_after_the_path_recovers() {
    let edit = json!({"path": "f", "edits": [{"oldText": "old", "newText": "new"}]});
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let mut hung = HungFile::create(dir.path().join("f"));
        hung.serve_once("old".to_string() + &" ".repeat(256 * 1024));
        let result = abort_stuck_call(EditTool { root: dir.path().to_owned(), timeout: agent_core::blocking::FS_TIMEOUT }, edit.clone()).await;
        // 并行的测试会启动子进程：它在 exec 之前短暂持有 FIFO 读端的副本，“打开写入”就不会卡住。重来一次。
        if result.as_ref().is_err_and(|e| e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)) {
            continue;
        }
        assert_aborted(result);
        assert_eq!(hung.late_writes().trim_end(), "");
        return;
    }
    panic!("saving never got stuck");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_aborted_while_reading_does_not_write_after_the_path_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    let mut hung = HungFile::create(path.clone());
    let edit = json!({"path": "f", "edits": [{"oldText": "old", "newText": "new"}]});
    assert_aborted(abort_stuck_call(EditTool { root: dir.path().to_owned(), timeout: agent_core::blocking::FS_TIMEOUT }, edit).await);
    hung.release("old");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!path.exists(), "the abandoned edit wrote {:?}", std::fs::read_to_string(&path));
}

/// ripgrep 引擎会打开每一级目录里的 `.ignore`；这里它是一个永远打不开的文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stuck_searches_can_be_aborted() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
    let _hung = HungFile::create(dir.path().join(".ignore"));
    let grep = abort_stuck_call(GrepTool { root: dir.path().to_owned(), timeout: crate::builtin::search::SEARCH_TIMEOUT }, json!({"pattern": "needle"})).await;
    assert_eq!(grep.unwrap_err().to_string(), "grep aborted");
    let find = abort_stuck_call(FindTool { root: dir.path().to_owned(), timeout: crate::builtin::search::SEARCH_TIMEOUT }, json!({"pattern": "*.txt"})).await;
    assert_eq!(find.unwrap_err().to_string(), "find aborted");
}

#[tokio::test]
async fn stuck_operation_times_out_with_an_actionable_error() {
    let dir = tempfile::tempdir().unwrap();
    let hung = HungFile::create(dir.path().join("f"));
    let path = hung.link.clone();
    let error = on_blocking_thread(&hung.link, Duration::from_millis(50), &CancellationToken::new(), move |_| Ok(std::fs::read(path)?)).await.unwrap_err();
    assert!(error.to_string().starts_with("filesystem operation timed out after"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_context_custom_fs_and_search_timeouts_take_effect() {
    let dir = tempfile::tempdir().unwrap();
    let _hung_file = HungFile::create(dir.path().join("f"));
    let _hung_ignore = HungFile::create(dir.path().join(".ignore"));
    let ctx = crate::ToolContext { cwd: dir.path().to_owned(), fs_timeout: Duration::from_millis(80), search_timeout: Duration::from_millis(80), ..Default::default() };
    let tools = crate::ToolRegistry::with_builtins().build(&["read".into(), "grep".into()], &ctx).unwrap();
    let read_err = tokio::time::timeout(Duration::from_secs(2), tools[0].execute("1", json!({"path": "f"}), CancellationToken::new(), Arc::new(|_| {})))
        .await
        .expect("read did not honour custom fs_timeout")
        .unwrap_err();
    assert!(read_err.to_string().starts_with("filesystem operation timed out after"), "{read_err}");
    let grep_err = tokio::time::timeout(Duration::from_secs(2), tools[1].execute("2", json!({"pattern": "x"}), CancellationToken::new(), Arc::new(|_| {})))
        .await
        .expect("grep did not honour custom search_timeout")
        .unwrap_err();
    assert!(grep_err.to_string().starts_with("filesystem operation timed out after"), "{grep_err}");
}
