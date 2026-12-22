//! 共享的出站 HTTP 客户端构建器。
//!
//! 所有 reqwest 客户端（LLM provider、工具、webhook、MCP streamable HTTP、测试）都从 [`client_builder`] 开始：
//! TLS 固定为 rustls + ring + webpki-roots（发布为静态 musl 二进制，不依赖 aws-lc / OpenSSL / 系统证书校验器）。
//! reqwest 以 `rustls-no-provider` 构建，没有进程级默认 crypto provider，因此不能直接用
//! `reqwest::Client::new()` / `reqwest::Client::builder()`（构建时会 panic）。
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// 连接空闲多久后开始发送 TCP keepalive 探测（有的 NAT / 代理空闲 30s 就回收连接）。
const KEEPALIVE_IDLE: Duration = Duration::from_secs(15);
/// 探测无应答时的重发间隔。
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// 连续多少次探测无应答才判定连接已死：共 90s，短暂断网不会中断正在思考的模型。
const KEEPALIVE_PROBES: u32 = 5;
/// 读取错误响应体的上限。是否重试只看状态码，停住的错误响应体不应占用流空闲超时（默认 30 分钟）。
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// 预配置的 rustls 客户端配置（只构建一次；`ClientConfig` 克隆很便宜，内部是 `Arc`）。
fn tls_config() -> rustls::ClientConfig {
    static CONFIG: OnceLock<rustls::ClientConfig> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            // rustls 0.23.48+ 把 ring 的 default_provider 标为 deprecated（ring 不支持后量子密钥交换）；仍按设计固定使用 ring。
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                // ring provider 支持 TLS 1.2 / 1.3 的默认套件，这里不会失败
                .expect("ring crypto provider supports the default TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            // reqwest 未启用 http2：只协商 HTTP/1.1
            tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            tls
        })
        .clone()
}

/// `reqwest::ClientBuilder`，已配置 rustls（ring + webpki-roots）和 TCP keepalive。调用方按需追加超时、重定向策略等后 `build()`。
///
/// keepalive 让长时间无输出的连接（推理模型思考、MCP 工具执行、同步 `/v1/chat`）不被 NAT / 防火墙静默断开，也能发现死连接。
/// 只协商 HTTP/1.1，因此没有 HTTP/2 PING。
pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder().tls_backend_preconfigured(tls_config()).tcp_keepalive(KEEPALIVE_IDLE).tcp_keepalive_interval(KEEPALIVE_INTERVAL).tcp_keepalive_retries(KEEPALIVE_PROBES);
    // Linux 上只要设置了 TCP_USER_TIMEOUT，内核就用它代替探测次数；reqwest 默认 30s，
    // 即静默的连接丢一个探测包就被断开。这里与上面的 keepalive 总时长保持一致。
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let builder = builder.tcp_user_timeout(KEEPALIVE_IDLE + KEEPALIVE_INTERVAL * KEEPALIVE_PROBES);
    builder
}

/// 没有额外选项的客户端（等价于以前的 `reqwest::Client::new()`）。
pub fn client() -> reqwest::Client {
    client_builder().build().expect("HTTP client setup failed")
}

/// LLM provider 客户端：在 [`client_builder`] 基础上加 30s 连接超时。没有总超时：流的时长由空闲超时限制。
pub fn llm_client_builder() -> reqwest::ClientBuilder {
    client_builder().connect_timeout(Duration::from_secs(30))
}

/// 非 2xx 响应的内容；不能及时读完时为空（按状态码分类不受影响）。
pub(crate) async fn error_body(response: reqwest::Response, idle_timeout: Duration) -> String {
    tokio::time::timeout(idle_timeout.min(ERROR_BODY_TIMEOUT), response.text()).await.ok().and_then(Result::ok).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_without_a_process_default_crypto_provider() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        client_builder().connect_timeout(Duration::from_secs(1)).build().unwrap();
        llm_client_builder().build().unwrap();
        let _ = client();
        let config = tls_config();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    /// The client's end of the connection to `server`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn client_socket(server: std::net::SocketAddr) -> i32 {
        let connected_to_server = |fd: &i32| {
            // SAFETY: all-zero bytes are a valid sockaddr_in, and `len` is its size.
            let mut peer: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of_val(&peer) as libc::socklen_t;
            let rc = unsafe { libc::getpeername(*fd, (&raw mut peer).cast(), &mut len) };
            rc == 0 && i32::from(peer.sin_family) == libc::AF_INET && u16::from_be(peer.sin_port) == server.port()
        };
        (0..4096).find(connected_to_server).expect("client socket not found")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn socket_option(fd: i32, level: i32, name: i32) -> i32 {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: `value` is a writable c_int of exactly `len` bytes for the duration of the call.
        let rc = unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &mut len) };
        assert_eq!(rc, 0, "getsockopt: {}", std::io::Error::last_os_error());
        value
    }

    /// Reads the options back from the socket: what the kernel does with a silent connection depends on nothing else.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn silent_connections_are_probed_and_survive_lost_probes() {
        #[cfg(target_os = "macos")]
        use libc::TCP_KEEPALIVE as TCP_IDLE;
        #[cfg(target_os = "linux")]
        use libc::TCP_KEEPIDLE as TCP_IDLE;
        for (name, builder) in [("any client", client_builder()), ("LLM client", llm_client_builder())] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let request = tokio::spawn(builder.build().unwrap().get(format!("http://{address}/")).send());
            let _connection = listener.accept().await.unwrap();
            let fd = client_socket(address);
            let tcp = |option| socket_option(fd, libc::IPPROTO_TCP, option);
            assert_ne!(socket_option(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0, "{name}");
            assert_eq!((tcp(TCP_IDLE), tcp(libc::TCP_KEEPINTVL), tcp(libc::TCP_KEEPCNT)), (15, 15, 5), "{name}");
            // Milliseconds, 15 + 5 * 15 seconds: anything shorter would cut off a connection after fewer lost probes.
            #[cfg(target_os = "linux")]
            assert_eq!(tcp(libc::TCP_USER_TIMEOUT), 90_000, "{name}");
            request.abort();
        }
    }

    #[tokio::test]
    async fn plain_http_requests_work() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").await.unwrap();
        });
        let body = client().get(format!("http://{address}/")).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "ok");
        server.await.unwrap();
    }
}
