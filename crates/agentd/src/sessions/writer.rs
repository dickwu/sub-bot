//! 会话 JSONL 的写入端。
//!
//! 每次写入都有时限：会话目录所在的卷卡住时（macOS TCC、失联的网络盘），运行仍然能继续、中止和结束。
//! 没写成的消息（无论是卡住还是出错）留在内存里，文件恢复后按原顺序补写——历史里缺一条工具调用或结果，
//! provider 就会拒绝整段历史。所以文件里永远是历史的一个前缀，中间不会缺。
use agent_ai::Message;
use agent_core::blocking;
use agent_session::Session;
use anyhow::Result;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

pub(super) struct SessionWriter {
    /// JSONL 路径；未持久化或已经 [`Self::close`] ⇒ None。单独保存：查询会话时不能等待正在写盘的 `file`
    path: Mutex<Option<PathBuf>>,
    /// 见 [`session_key`]
    key: PathBuf,
    limit: Duration,
    state: Arc<State>,
}

struct State {
    /// 写盘期间一直持锁
    file: Mutex<Option<Session>>,
    /// 还没有写入文件的消息，按上下文顺序
    unsaved: Mutex<VecDeque<Message>>,
    /// 最近一次写入以出错结束；还没返回、或者没能开始的写入不算
    failing: AtomicBool,
}

/// 写入、恢复和删除同一个会话文件时共用的 key：`blocking::run_exclusive` 让它们逐个执行，
/// 即使发起写入的会话已经离开内存、而那次写入还卡着。
pub(super) fn session_key(dir: &Path, id: &str) -> PathBuf {
    dir.join(id)
}

impl State {
    /// 按顺序写入排队的消息；出错时这一条和之后的都留在队列里。
    fn flush(&self, session: &mut Session) -> Result<()> {
        // 排队等 file 期间，前一次写入可能刚出过错
        self.failing.store(false, Ordering::Relaxed);
        loop {
            // 写盘之前放开 unsaved：卡住期间新消息仍要能排队
            let next = self.unsaved.lock().unwrap().front().cloned();
            let Some(message) = next else { return Ok(()) };
            session.append_message(message).inspect_err(|_| self.failing.store(true, Ordering::Relaxed))?;
            self.unsaved.lock().unwrap().pop_front();
        }
    }
}

impl SessionWriter {
    /// `session` 为 None ⇒ 未持久化，所有写入都是空操作。
    pub fn new(session: Option<Session>, limit: Duration) -> Self {
        let path = session.as_ref().map(|s| s.path.clone());
        let key = session.as_ref().and_then(|s| s.path.parent().map(|dir| session_key(dir, &s.id))).unwrap_or_default();
        Self { path: Mutex::new(path), key, limit, state: Arc::new(State { file: Mutex::new(session), unsaved: Default::default(), failing: Default::default() }) }
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.path.lock().unwrap().clone()
    }

    /// 追加一条消息。返回错误时消息也不会丢：文件恢复后由之后的写入（或这次卡住的写入自己）补写。
    pub fn append(&self, message: &Message) -> Result<()> {
        if self.path().is_none() {
            return Ok(());
        }
        self.state.unsaved.lock().unwrap().push_back(message.clone());
        self.update(|_| Ok(())).map(drop)
    }

    /// 先补写没写成的消息，再在文件上执行 `op`。未持久化 ⇒ `Ok(None)`。
    pub fn update<T: Send + 'static>(&self, op: impl FnOnce(&mut Session) -> Result<T> + Send + 'static) -> Result<Option<T>> {
        if self.path().is_none() {
            return Ok(None);
        }
        let state = self.start();
        blocking::run_in_place(&self.key, self.limit, move |_| {
            let mut file = state.file.lock().unwrap();
            let Some(session) = file.as_mut() else { return Ok(None) };
            state.flush(session)?;
            let out = op(session)?;
            // op 可能卡了很久：期间排队的消息没有别人会写
            state.flush(session)?;
            Ok(Some(out))
        })?
    }

    /// 开始一次写入。
    fn start(&self) -> Arc<State> {
        self.state.failing.store(false, Ordering::Relaxed);
        self.state.clone()
    }

    /// 只在内存里、等着补写的消息数。
    pub fn unsaved(&self) -> usize {
        self.state.unsaved.lock().unwrap().len()
    }

    /// 有等着补写的消息，而且文件只是没有响应。写入出错的文件可能永远不会恢复，不值得一直等下去。
    pub fn awaits_file(&self) -> bool {
        self.unsaved() > 0 && !self.state.failing.load(Ordering::Relaxed)
    }

    /// 只补写，返回有没有写。没有排队的消息，或者正在进行的写入会自己补写时，什么都不做，也不等待。
    pub async fn save_queued(&self) -> Result<bool> {
        if self.unsaved() == 0 || self.state.file.try_lock().is_err() {
            return Ok(false);
        }
        let state = self.start();
        blocking::run_exclusive(&self.key, self.limit, move |_| state.file.lock().unwrap().as_mut().map_or(Ok(()), |session| state.flush(session))).await??;
        Ok(true)
    }

    /// 停止持久化，返回文件路径；之后的消息不会再写盘（也不会重新创建文件）。会等待正在进行的写入。
    pub fn close(&self) -> Option<PathBuf> {
        let path = self.path.lock().unwrap().take();
        *self.state.file.lock().unwrap() = None;
        self.state.unsaved.lock().unwrap().clear();
        path
    }

    /// 占住会话文件，模拟一次迟迟不返回的写入；丢弃返回值时放行。
    #[cfg(test)]
    pub fn stall(&self) -> std::sync::mpsc::Sender<()> {
        let state = self.state.clone();
        crate::hung_fs_tests::stall(move |wait| {
            let _file = state.file.lock().unwrap();
            wait();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hung_fs_tests::{eventually, hang_file},
        sessions_tests::TempDir,
    };
    use agent_core::blocking::BlockingError;

    const LIMIT: Duration = Duration::from_millis(100);

    fn writer(dir: &TempDir) -> (SessionWriter, PathBuf) {
        let writer = SessionWriter::new(Some(Session::create(&dir.0, "default").unwrap()), LIMIT);
        let path = writer.path().unwrap();
        (writer, path)
    }

    fn saved(path: &Path) -> Vec<Message> {
        Session::read(path).unwrap().active_messages()
    }

    /// 操作自己卡住时，期间排队的消息只能由它补写：之后可能不会再有别的写入。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn messages_queued_behind_a_stuck_operation_are_saved_when_it_returns() {
        let dir = TempDir::new();
        let (writer, path) = writer(&dir);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let stuck = writer.update(move |_| Ok(released.recv().is_ok()));
        assert_eq!(stuck.unwrap_err().downcast_ref(), Some(&BlockingError::TimedOut(LIMIT)));
        let messages = ["one", "two"].map(Message::user_text);
        for message in &messages {
            assert_eq!(writer.append(message).unwrap_err().downcast_ref(), Some(&BlockingError::Unresponsive));
        }
        assert!(saved(&path).is_empty());
        drop(release);
        eventually("the queued messages were not saved", async || saved(&path) == messages).await;
    }

    /// 历史可以停在某一条，但不能缺一段：provider 会拒绝没有结果的工具调用。
    #[test]
    fn an_io_error_leaves_no_gap() {
        let dir = TempDir::new();
        let (writer, path) = writer(&dir);
        let backup = path.with_extension("backup");
        let messages = ["before", "failed", "failed too", "after"].map(Message::user_text);
        writer.append(&messages[0]).unwrap();
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        writer.append(&messages[1]).unwrap_err();
        writer.append(&messages[2]).unwrap_err();
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        writer.append(&messages[3]).unwrap();
        assert_eq!(saved(&path), messages);
    }

    /// 一次写入排队期间，前一次写入出了错；轮到它时文件卡住了。那次旧的错误不能算到它头上。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn an_earlier_error_does_not_count_against_a_write_that_hangs() {
        let dir = TempDir::new();
        let (writer, path) = writer(&dir);
        let earlier = writer.stall();
        writer.append(&Message::user_text("stuck")).unwrap_err();
        writer.state.failing.store(true, Ordering::Relaxed);
        let _hung = hang_file(&path);
        drop(earlier);
        eventually("the hung write counts as failed", async || writer.awaits_file()).await;
    }

    #[test]
    fn a_closed_writer_never_recreates_the_file() {
        let dir = TempDir::new();
        let (writer, path) = writer(&dir);
        assert_eq!(writer.close(), Some(path.clone()));
        std::fs::remove_file(&path).unwrap();
        writer.append(&Message::user_text("late")).unwrap();
        assert_eq!(writer.update(|_| Ok(())).unwrap(), None);
        assert_eq!((writer.path(), writer.close()), (None, None));
        assert!(!path.exists());
    }
}
