//! 工具卡在打不开的路径上时（macOS TCC、失联的网络盘），真实的进程仍然服务其它请求，并且能正常退出。
//! 用没有写者的 FIFO 制造真实的卡死：`open()` 一直阻塞在内核里，而且无法取消。
#![cfg(unix)]

#[path = "support/cli.rs"]
mod cli;

use cli::{command, output, TempDir};
use serde_json::{json, Value};
use std::{fs, os::unix::ffi::OsStrExt, process::Stdio, time::Duration};
use tokio::process::Command;

const HUNG_READ: &str = r#"/tool read {"path":"pipe"}"#;

fn workspace_with_hung_file() -> TempDir {
    let dir = TempDir::new();
    let pipe = std::ffi::CString::new(dir.0.join("pipe").as_os_str().as_bytes()).unwrap();
    // SAFETY: pipe 是以 NUL 结尾的合法路径。
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
    dir
}

fn sub_bot(dir: &TempDir) -> Command {
    let mut cmd = command(&dir.0);
    cmd.args(["--provider", "faux", "--log-dir", "-", "--workspace"]).arg(&dir.0).arg("--data-dir").arg(dir.0.join("data"));
    cmd
}

#[tokio::test]
async fn serve_keeps_serving_and_exits_while_tools_are_stuck() {
    let dir = workspace_with_hung_file();
    let log = dir.0.join("serve.stderr");
    let mut daemon = sub_bot(&dir)
        .env("TOKIO_WORKER_THREADS", "2")
        .args(["--log-level", "debug", "serve", "--bind", "none", "--unix-socket"])
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let log = || fs::read_to_string(&log).unwrap();
    let logged = async |what: &str, count: usize| {
        let wait = async {
            while log().matches(what).count() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.unwrap_or_else(|_| panic!("expected {count} x {what:?} in: {}", log()));
    };
    logged("Unix socket listening", 1).await;
    // 比 worker 多；客户端一直等到测试结束
    let _stuck: Vec<_> = (0..3).map(|_| sub_bot(&dir).args(["ask", HUNG_READ]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()).collect();
    logged("tool started", 3).await;
    let reply = output(sub_bot(&dir).args(["ask", "--timeout", "5", "hi"])).await;
    assert_eq!(String::from_utf8_lossy(&reply.stdout), "echo: hi\n", "{}", String::from_utf8_lossy(&reply.stderr));

    // SAFETY: daemon 是本测试仍在运行的子进程。
    assert_eq!(unsafe { libc::kill(daemon.id().unwrap() as i32, libc::SIGTERM) }, 0);
    let exit = tokio::time::timeout(Duration::from_secs(10), daemon.wait()).await.unwrap_or_else(|_| panic!("serve did not exit while a system call was stuck: {}", log())).unwrap();
    assert!(exit.success(), "{exit}: {}", log());
}

#[tokio::test]
async fn run_exits_after_giving_up_on_a_stuck_tool() {
    let dir = workspace_with_hung_file();
    let config = dir.0.join("config.json");
    fs::write(&config, json!({"pricing": {"source": "builtin"}, "profiles": {"default": {"workspaceRoots": [dir.0], "runTimeoutSecs": 1}}}).to_string()).unwrap();
    let out = output(sub_bot(&dir).arg("--config").arg(&config).args(["run", "--json", HUNG_READ])).await;
    let result: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(result["toolCalls"], 1, "{result}");
}
