//! 逐行读取 stdio MCP 服务器的 stderr。
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

/// 每行保留的字符数，以及它们最多占用的 UTF-8 字节数
const LINE_CHARS: usize = 500;
const LINE_BYTES: usize = LINE_CHARS * 4;

/// 一直读到 EOF，逐行交给 `on_line`。不能提前停：读端一关，服务器下一次写日志就会失败（EPIPE），多数会因此退出。
/// 所以非 UTF-8 字节换成替换字符，而不是当作读取错误；过长的行只保留开头，其余读掉即丢，不占内存。
pub(super) async fn read_lines(stderr: impl AsyncRead + Unpin, mut on_line: impl FnMut(String)) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        let (used, complete) = match reader.fill_buf().await {
            Ok(chunk) if !chunk.is_empty() => {
                let end = chunk.iter().position(|b| *b == b'\n');
                let text = &chunk[..end.unwrap_or(chunk.len())];
                line.extend_from_slice(&text[..text.len().min(LINE_BYTES - line.len())]);
                (end.map_or(chunk.len(), |i| i + 1), end.is_some())
            }
            _ => break,
        };
        reader.consume(used);
        if complete {
            on_line(decode(&line));
            line.clear();
        }
    }
    if !line.is_empty() {
        on_line(decode(&line));
    }
}

fn decode(line: &[u8]) -> String {
    String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).chars().take(LINE_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines(stderr: &[u8]) -> Vec<String> {
        let mut lines = vec![];
        read_lines(stderr, |line| lines.push(line)).await;
        lines
    }

    #[tokio::test]
    async fn reads_to_the_end_whatever_the_bytes() {
        assert_eq!(lines(b"started\r\ncaf\xe9\n\nlast words").await, ["started", "caf\u{fffd}", "", "last words"]);
    }

    #[tokio::test]
    async fn long_lines_keep_only_their_start() {
        let long = "长".repeat(100_000);
        let expected = "长".repeat(LINE_CHARS);
        assert_eq!(lines(format!("{long}\nnext\n").as_bytes()).await, [expected.as_str(), "next"]);
    }
}
