//! 服务端接受了连接却不再响应（例如卡死的 daemon）时，CLI 命令必须自己结束。
use crate::{ask, turns, Cli, Cmd};
use axum::{
    routing::{get, post},
    Router,
};
use clap::Parser;
use std::time::Duration;

const SESSION: &str = "6f1f3a52-3c4e-4a52-9a4e-0d6a4d1f2b11";

/// 永不返回的处理函数。从收到请求起冻结时钟：此后只有计时器能推动时间，测试不必真的等到超时。
async fn unresponsive() {
    tokio::time::pause();
    std::future::pending().await
}

async fn serve() -> String {
    let app = Router::new().route("/v1/sessions/{id}/turns", post(unresponsive)).route("/v1/sessions/{id}", get(unresponsive));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// 等命令自己结束，返回经过的（虚拟）时间；一天之后仍未结束 ⇒ 它没有任何时限。
async fn finishes<T>(command: impl std::future::Future<Output = T>) -> (T, Duration) {
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(24 * 3600), command).await.expect("the command waits for the server forever");
    (result, started.elapsed())
}

#[tokio::test]
async fn turns_gives_up_on_an_unresponsive_server() {
    let url = serve().await;
    let Cmd::Turns(args) = Cli::try_parse_from(["sub-bot", "turns", SESSION, "--add", "3", "--url", &url]).unwrap().cmd else { panic!("expected turns") };
    let (result, _) = finishes(turns::run(&args, std::env::temp_dir())).await;
    // 重复一次 --add 可能会加两次，所以要说明结果未知
    assert_eq!(result.unwrap_err().to_string(), "server did not respond within 60 seconds; the change may still take effect");
}

/// `ask --json` 在结果已经输出之后还会取一次会话视图；取不到不能拖住退出。
#[tokio::test]
async fn ask_exits_without_the_session_state_it_cannot_get() {
    let client = ask::Client::new(None, Some(serve().await), None).unwrap();
    let (state, waited) = finishes(client.session_state(SESSION.parse().unwrap())).await;
    assert_eq!(state, None);
    assert!(waited < Duration::from_secs(30), "{waited:?}");
}

#[tokio::test]
async fn ask_timeout_covers_the_turn_budget_of_an_existing_session() {
    let url = serve().await;
    let args = ["sub-bot", "ask", "hi", "--session", SESSION, "--max-turns", "3", "--timeout", "7", "--url", &url];
    let Cmd::Ask(args) = Cli::try_parse_from(args).unwrap().cmd else { panic!("expected ask") };
    let (result, waited) = finishes(ask::run(&args, std::env::temp_dir(), None, None, None)).await;
    assert_eq!(result.unwrap_err().to_string(), "ask timed out after 7 seconds; server-side work may still be running");
    assert!(waited < Duration::from_secs(8), "{waited:?}");
}
