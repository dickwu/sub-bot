//! 流式响应的 SSE 读取，三种线上格式共用：空闲超时、body 错误分类、字节统计和按行切分只在这里实现一次。
use crate::retry::{record_bytes, CallError};
use std::{borrow::Cow, ops::Range, time::Duration};

/// 逐条返回响应体里 `data:` 行的内容；其它字段、注释（keep-alive）和空行被跳过。
pub(crate) struct SseReader {
    response: reqwest::Response,
    idle_timeout: Duration,
    lines: Lines,
}

impl SseReader {
    pub(crate) fn new(response: reqwest::Response, idle_timeout: Duration) -> Self {
        Self { response, idle_timeout, lines: Lines::default() }
    }

    /// 下一条 `data:` 的内容；响应体结束时返回 `None`。每收到一个分块重新计算空闲超时。
    pub(crate) async fn next(&mut self) -> Result<Option<Cow<'_, str>>, CallError> {
        let data = loop {
            if let Some(data) = self.lines.next_data() {
                break data;
            }
            let chunk = tokio::time::timeout(self.idle_timeout, self.response.chunk())
                .await
                .map_err(|_| format!("stream idle timeout after {}s", self.idle_timeout.as_secs_f64()))?
                .map_err(CallError::body)?;
            let Some(chunk) = chunk else { return Ok(None) };
            record_bytes(chunk.len());
            self.lines.push(&chunk);
        };
        Ok(Some(String::from_utf8_lossy(self.lines.buf[data].trim_ascii())))
    }
}

/// 按字节切分 LF，多字节 UTF-8 字符跨分块也不会被截断。已返回的行在下一个分块到达时一次性移除，
/// 每个字节只查找一次，所以分很多块到达的长行也只需线性时间。
#[derive(Default)]
struct Lines {
    buf: Vec<u8>,
    /// 第一个尚未返回的行的起点
    start: usize,
    /// `buf[start..searched]` 里没有 LF
    searched: usize,
}

impl Lines {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.drain(..self.start);
        self.searched -= self.start;
        self.start = 0;
        self.buf.extend_from_slice(chunk);
    }

    /// 下一个完整的 `data:` 行，返回冒号之后的范围。
    fn next_data(&mut self) -> Option<Range<usize>> {
        const FIELD: &[u8] = b"data:";
        while let Some(length) = self.buf[self.searched..].iter().position(|byte| *byte == b'\n') {
            let line = self.start..self.searched + length;
            self.start = line.end + 1;
            self.searched = self.start;
            if self.buf[line.clone()].starts_with(FIELD) {
                return Some(line.start + FIELD.len()..line.end);
            }
        }
        self.searched = self.buf.len();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{stream, StreamExt};
    use std::io;

    fn reader(chunks: impl futures::Stream<Item = io::Result<Vec<u8>>> + Send + 'static, idle_timeout: Duration) -> SseReader {
        SseReader::new(axum::http::Response::new(reqwest::Body::wrap_stream(chunks)).into(), idle_timeout)
    }

    async fn read_all(body: &[u8], chunk_size: usize) -> Vec<String> {
        let chunks: Vec<_> = body.chunks(chunk_size).map(|chunk| Ok(chunk.to_vec())).collect();
        let mut reader = reader(stream::iter(chunks), Duration::from_secs(5));
        let mut out = vec![];
        while let Some(data) = reader.next().await.map_err(|error| error.reason).unwrap() {
            out.push(data.into_owned());
        }
        out
    }

    #[tokio::test]
    async fn chunk_boundaries_do_not_matter() {
        let body = "event: a\r\ndata: {\"delta\":\"你好\"}\r\n\r\n: keep-alive\n\ndata:no space\nid: 1\ndata: \n\ndata: [DONE]\n\n".as_bytes();
        for chunk_size in 1..=body.len() {
            assert_eq!(read_all(body, chunk_size).await, ["{\"delta\":\"你好\"}", "no space", "", "[DONE]"], "chunks of {chunk_size}");
        }
    }

    #[tokio::test]
    async fn broken_characters_are_replaced_and_a_cut_off_line_is_dropped() {
        assert_eq!(read_all(b"data: a\xffb\n\ndata: cut o", 4).await, ["a\u{fffd}b"]);
    }

    #[tokio::test]
    async fn body_errors_keep_their_reason_and_name_the_cause() {
        let chunks = [Ok(b"data: first\n\n".to_vec()), Err(io::Error::new(io::ErrorKind::ConnectionReset, "connection reset by peer"))];
        let mut reader = reader(stream::iter(chunks), Duration::from_secs(5));
        assert_eq!(reader.next().await.ok().flatten().as_deref(), Some("first"));
        let error = reader.next().await.expect_err("the reset must be reported");
        assert_eq!((error.reason.as_str(), error.kind, error.transient), ("stream body read error", "stream_error", true));
        assert!(error.cause.as_deref().unwrap().contains("connection reset by peer"), "{:?}", error.cause);
    }

    #[tokio::test]
    async fn every_chunk_restarts_the_idle_timeout() {
        let chunks = stream::iter(0..6).then(|i| async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            Ok(if i == 5 { b"data: done\n".to_vec() } else { b": thinking\n".to_vec() })
        });
        let mut reader = reader(chunks.chain(stream::pending()), Duration::from_millis(250));
        assert_eq!(reader.next().await.ok().flatten().as_deref(), Some("done"));
        let error = reader.next().await.expect_err("silence must end the stream");
        assert_eq!((error.reason.as_str(), error.kind, error.transient), ("stream idle timeout after 0.25s", "idle_timeout", true));
    }
}
