//! 阻塞文件系统操作的统一出口：移出 async worker、限时，并限制同时卡住的线程数。
//!
//! macOS TCC（外接卷、桌面 / 文稿目录等）和失联的网络盘会让 `open()` / `stat()` 无限期阻塞，而阻塞的系统调用无法取消：
//! 超时之后线程仍然卡着。所以只加超时不够，还需要限制卡住的线程数，否则反复重试会耗尽 tokio 阻塞池
//! （DNS 解析、stdin、`tokio::fs` 共用它），一个坏路径又会拖垮整个进程：
//! - 每个路径最多占用 `MAX_PER_PATH` 个线程，全部路径合计最多 `MAX_IN_FLIGHT` 个；等待空位的调用不占线程；
//! - 路径上已有超时未返回的操作时立即失败；同一个卷上这样的操作占到空位的四分之一时，整个卷都立即失败。
//!   那些系统调用一旦返回，路径自动恢复可用。
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::Notify,
    time::{timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// 单次文件系统操作的默认时限：容得下外接硬盘从休眠中起转，又不会让调用方无限等待。
pub const FS_TIMEOUT: Duration = Duration::from_secs(30);

/// 同时在途（含已超时但仍卡住）的操作上限，远小于 tokio 阻塞池默认的 512 个线程。
const MAX_IN_FLIGHT: usize = 128;

/// 同一路径上的在途上限。
const MAX_PER_PATH: usize = 8;

/// [`run_in_place`] 在时限之外多等的时间：只在 runtime 没有空闲 worker、无法按时答复时用到。
const RUNTIME_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingError {
    /// 本次操作没有在时限内返回
    TimedOut(Duration),
    /// 同一路径（或同一个卷）上更早的操作已经超时，且仍未返回
    Unresponsive,
    /// 在途操作达到上限，时限内没有等到空位
    Saturated,
    /// 操作 panic（内容只进 panic hook，不返回给调用方）
    Panicked,
}

impl std::fmt::Display for BlockingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const HINT: &str = "the volume may be offline or waiting for a macOS privacy prompt";
        match self {
            Self::TimedOut(limit) => write!(f, "filesystem operation timed out after {}s ({HINT})", limit.as_secs()),
            Self::Unresponsive => write!(f, "filesystem is still not responding to earlier operations on this path or volume ({HINT})"),
            Self::Saturated => f.write_str("too many filesystem operations are in progress; try again later"),
            Self::Panicked => f.write_str("filesystem operation failed unexpectedly"),
        }
    }
}

impl std::error::Error for BlockingError {}

/// 一次在途操作；过了 `deadline` 仍在登记表里，说明它的系统调用卡住了。不含排队时间。
struct InFlight {
    path: PathBuf,
    deadline: Instant,
}

/// 往往一起卡住的范围：外接卷 `/Volumes/<name>`，其它位置取前三级目录（例如受 TCC 保护的 `/Users/<user>/Documents`）。
fn area(path: &Path) -> PathBuf {
    let levels = if path.starts_with("/Volumes") { 2 } else { 3 };
    path.components().take(1 + levels).collect()
}

struct Pool {
    in_flight: Mutex<Vec<Arc<InFlight>>>,
    /// 每次有操作注销时通知等待空位的调用
    freed: Notify,
    max_in_flight: usize,
}

/// 随阻塞线程存活：系统调用真正返回（或 panic）时才注销，而不是在调用方放弃等待时。
struct Ticket {
    op: Arc<InFlight>,
    pool: Arc<Pool>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.pool.in_flight.lock().unwrap().retain(|op| !Arc::ptr_eq(op, &self.op));
        self.pool.freed.notify_waiters();
        if Instant::now() >= self.op.deadline {
            tracing::info!(path = ?self.op.path, "stuck filesystem operation returned");
        }
    }
}

impl Pool {
    fn new(max_in_flight: usize) -> Arc<Self> {
        Arc::new(Self { in_flight: Default::default(), freed: Notify::new(), max_in_flight })
    }

    /// 路径上有已经超时、但系统调用仍未返回的操作，或者整个 [`area`] 里这样的操作已经太多。
    fn is_stuck(&self, path: &Path) -> bool {
        let (now, area) = (Instant::now(), area(path));
        let mut nearby = 0;
        for op in self.in_flight.lock().unwrap().iter().filter(|op| now >= op.deadline) {
            if op.path == path {
                return true;
            }
            nearby += usize::from(op.path.starts_with(&area));
        }
        nearby >= (self.max_in_flight / 4).max(1)
    }

    fn try_register(self: &Arc<Self>, path: &Path, deadline: Instant, per_path: usize) -> Option<Ticket> {
        let mut in_flight = self.in_flight.lock().unwrap();
        if in_flight.len() >= self.max_in_flight || in_flight.iter().filter(|op| op.path == path).count() >= per_path {
            return None;
        }
        let op = Arc::new(InFlight { path: path.to_owned(), deadline });
        in_flight.push(op.clone());
        Some(Ticket { op, pool: self.clone() })
    }

    /// 等待空位，最晚到 `give_up`。
    async fn register(self: &Arc<Self>, path: &Path, limit: Duration, give_up: Instant, per_path: usize) -> Result<Ticket, BlockingError> {
        // 不用排队时与调用方同时到期：调用方放弃后紧接着的重试才会立即失败，而不是再等一个时限
        let mut deadline = give_up;
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            // 先登记等待再检查，否则会漏掉两者之间的释放
            freed.as_mut().enable();
            if self.is_stuck(path) {
                return Err(BlockingError::Unresponsive);
            }
            if let Some(ticket) = self.try_register(path, deadline, per_path) {
                return Ok(ticket);
            }
            if timeout_at(give_up, freed).await.is_err() {
                return Err(if self.is_stuck(path) { BlockingError::Unresponsive } else { BlockingError::Saturated });
            }
            deadline = Instant::now() + limit;
        }
    }

    async fn run<T: Send + 'static>(self: &Arc<Self>, path: &Path, limit: Duration, per_path: usize, op: impl FnOnce(&CancellationToken) -> T + Send + 'static) -> Result<T, BlockingError> {
        let give_up = Instant::now() + limit;
        let ticket = self.register(path, limit, give_up, per_path).await?;
        let abandoned = CancellationToken::new();
        let _abandon_on_drop = abandoned.clone().drop_guard();
        let span = tracing::Span::current();
        let task = tokio::task::spawn_blocking(move || {
            let _ticket = ticket;
            span.in_scope(|| op(&abandoned))
        });
        match timeout_at(give_up, task).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(BlockingError::Panicked),
            Err(_) => {
                tracing::warn!(?path, limit_secs = limit.as_secs(), "filesystem operation is stuck; its thread is abandoned until the system call returns");
                Err(BlockingError::TimedOut(limit))
            }
        }
    }
}

static POOL: LazyLock<Arc<Pool>> = LazyLock::new(|| Pool::new(MAX_IN_FLIGHT));

/// 在阻塞线程上执行 `op`，最多等待 `limit`。`path` 是可能卡住的路径，用来识别“仍未恢复”的重复访问。
/// 调用方放弃（超时或 future 被丢弃）时 `op` 收到的 token 被取消：有副作用的步骤之前应先检查它。
pub async fn run<T: Send + 'static>(path: &Path, limit: Duration, op: impl FnOnce(&CancellationToken) -> T + Send + 'static) -> Result<T, BlockingError> {
    POOL.run(path, limit, MAX_PER_PATH, op).await
}

/// 同 [`run`]，但同一 `path` 上的操作逐个执行（例如恢复 / 删除同一个会话文件）。
/// 前一个操作的调用方即使已经放弃，也要等它的线程真正结束。
pub async fn run_exclusive<T: Send + 'static>(path: &Path, limit: Duration, op: impl FnOnce(&CancellationToken) -> T + Send + 'static) -> Result<T, BlockingError> {
    POOL.run(path, limit, 1, op).await
}

/// 同步代码所在的多线程 runtime；`block_in_place` 在 current_thread runtime 里会 panic。
fn multi_thread_runtime() -> Option<Handle> {
    Handle::try_current().ok().filter(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread)
}

/// 同 [`run_exclusive`]，供同步代码使用（例如逐条消息持久化）：多线程 runtime 下让出当前 worker 并限时等待；
/// 其它环境直接执行 `op`，没有时限。
pub fn run_in_place<T: Send + 'static>(path: &Path, limit: Duration, op: impl FnOnce(&CancellationToken) -> T + Send + 'static) -> Result<T, BlockingError> {
    let Some(runtime) = multi_thread_runtime() else { return Ok(op(&CancellationToken::new())) };
    let (done, result) = std::sync::mpsc::sync_channel(1);
    let path = path.to_owned();
    let task = runtime.spawn(
        async move {
            let _ = done.send(run_exclusive(&path, limit, op).await);
        }
        .in_current_span(),
    );
    // runtime 退出时任务被丢弃，通道随之关闭，这里立即返回
    tokio::task::block_in_place(|| result.recv_timeout(limit + RUNTIME_GRACE)).unwrap_or_else(|_| {
        task.abort();
        Err(BlockingError::TimedOut(limit))
    })
}

/// 同步代码里不能放弃的短阻塞 I/O（结果丢不得，只能等）：多线程 runtime 下让出当前 worker，其它任务照常推进；其它环境直接执行。
pub fn in_place<T>(op: impl FnOnce() -> T) -> T {
    match multi_thread_runtime() {
        Some(_) => tokio::task::block_in_place(op),
        None => op(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    const SHORT: Duration = Duration::from_millis(50);
    /// 卡住的操作最终会自行放行，这样实现有误时测试是失败而不是永久挂起。
    const GIVE_UP: Duration = Duration::from_secs(3);

    /// 模拟卡住的系统调用：不理会取消，直到 `release` 被发送或丢弃。
    fn hang() -> (mpsc::Sender<()>, impl FnOnce(&CancellationToken) + Send + 'static) {
        let (release, wait) = mpsc::channel::<()>();
        (release, move |_: &CancellationToken| {
            let _ = wait.recv_timeout(GIVE_UP);
        })
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < GIVE_UP, "{what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn returns_the_value_of_a_completed_operation() {
        assert_eq!(Pool::new(1).run(Path::new("/ok"), GIVE_UP, MAX_PER_PATH, |_| 42).await, Ok(42));
    }

    #[tokio::test]
    async fn hung_operation_times_out_while_the_runtime_keeps_running() {
        let pool = Pool::new(4);
        let (release, op) = hang();
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let started = Instant::now();
        assert_eq!(pool.run(Path::new("/hung"), SHORT, MAX_PER_PATH, op).await, Err(BlockingError::TimedOut(SHORT)));
        assert!(started.elapsed() < GIVE_UP, "waited for the stuck operation");
        assert!(ticks.load(Ordering::SeqCst) > 0, "the single runtime thread was blocked");
        ticker.abort();
        drop(release);
    }

    #[tokio::test]
    async fn retries_on_a_stuck_path_fail_fast_until_it_recovers() {
        let pool = Pool::new(4);
        let (release, op) = hang();
        let _ = pool.run(Path::new("/hung"), SHORT, MAX_PER_PATH, op).await;

        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let started = Instant::now();
        let retry = pool.run(Path::new("/hung"), GIVE_UP, MAX_PER_PATH, move |_| counter.fetch_add(1, Ordering::SeqCst)).await;
        assert_eq!(retry, Err(BlockingError::Unresponsive));
        assert!(started.elapsed() < GIVE_UP / 2, "retry waited instead of failing fast");
        assert_eq!(attempts.load(Ordering::SeqCst), 0, "retry must not occupy another thread");
        // 其它路径不受影响
        assert_eq!(pool.run(Path::new("/healthy"), GIVE_UP, MAX_PER_PATH, |_| "ok").await, Ok("ok"));

        drop(release);
        eventually("path did not recover", || pool.in_flight.lock().unwrap().is_empty()).await;
        assert_eq!(pool.run(Path::new("/hung"), GIVE_UP, MAX_PER_PATH, |_| "back").await, Ok("back"));
    }

    /// 调用方一放弃，紧接着的重试就必须看到路径已经卡住，哪怕从调用到登记之间线程被抢占了很久。
    #[tokio::test]
    async fn a_path_is_stuck_as_soon_as_the_caller_gives_up() {
        let (pool, path) = (Pool::new(4), Path::new("/hung"));
        let give_up = Instant::now();
        let _ticket = pool.register(path, GIVE_UP, give_up, MAX_PER_PATH).await.unwrap();
        assert!(pool.is_stuck(path));
    }

    /// 尚未超时的在途操作不影响同一路径上的并发访问（例如并行读取同一个文件）。
    #[tokio::test]
    async fn concurrent_operations_on_a_healthy_path_all_run() {
        let pool = Pool::new(4);
        let (release, op) = hang();
        let slow = tokio::spawn({
            let pool = pool.clone();
            async move { pool.run(Path::new("/same"), GIVE_UP, MAX_PER_PATH, op).await }
        });
        eventually("slow operation did not start", || !pool.in_flight.lock().unwrap().is_empty()).await;
        assert_eq!(pool.run(Path::new("/same"), GIVE_UP, MAX_PER_PATH, |_| 1).await, Ok(1));
        drop(release);
        assert_eq!(slow.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn stuck_operations_never_exceed_the_cap() {
        let pool = Pool::new(2);
        let mut releases = vec![];
        for path in ["/a", "/b"] {
            let (release, op) = hang();
            releases.push(release);
            assert_eq!(pool.run(Path::new(path), SHORT, MAX_PER_PATH, op).await, Err(BlockingError::TimedOut(SHORT)));
        }
        assert_eq!(pool.run(Path::new("/c"), SHORT, MAX_PER_PATH, |_| ()).await, Err(BlockingError::Saturated));
        drop(releases);
        assert_eq!(pool.run(Path::new("/c"), GIVE_UP, MAX_PER_PATH, |_| ()).await, Ok(()));
    }

    /// 轮询一个卡住的路径（每次都很快放弃）只能占用固定数量的线程，不会挤掉其它路径。
    #[tokio::test]
    async fn one_hung_path_cannot_use_up_the_pool() {
        let pool = Pool::new(MAX_PER_PATH + 1);
        let started = Arc::new(AtomicUsize::new(0));
        let mut releases = vec![];
        for _ in 0..MAX_PER_PATH * 3 {
            let (release, op) = hang();
            releases.push(release);
            let (pool, started) = (pool.clone(), started.clone());
            tokio::spawn(async move {
                pool.run(Path::new("/hung"), GIVE_UP, MAX_PER_PATH, move |token| {
                    started.fetch_add(1, Ordering::SeqCst);
                    op(token)
                })
                .await
            });
        }
        eventually("hung operations did not start", || started.load(Ordering::SeqCst) == MAX_PER_PATH).await;
        assert_eq!(pool.run(Path::new("/healthy"), GIVE_UP / 2, MAX_PER_PATH, |_| "ok").await, Ok("ok"));
        assert_eq!(started.load(Ordering::SeqCst), MAX_PER_PATH);
        drop(releases);
    }

    /// 排队的时间不算执行时间：等到空位后才开始的操作不能一开始就“快要超时”，否则健康的路径会被当作卡住。
    #[tokio::test]
    async fn time_spent_in_the_queue_does_not_make_a_path_look_stuck() {
        let pool = Pool::new(4);
        let path = Path::new("/busy");
        let run = |limit, op| {
            let pool = pool.clone();
            tokio::spawn(async move { pool.run(path, limit, 1, op).await })
        };
        let admitted = async || {
            while pool.in_flight.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        };
        // 有阻塞操作在执行时，暂停的时钟只在 advance 时前进
        tokio::time::pause();
        let (first_done, op) = hang();
        let first = run(Duration::from_secs(60), op);
        admitted().await;
        let (second_done, op) = hang();
        let second = run(Duration::from_secs(10), op);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(9)).await;
        drop(first_done);
        assert_eq!(first.await.unwrap(), Ok(()));
        admitted().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(second.await.unwrap(), Err(BlockingError::TimedOut(Duration::from_secs(10))), "the caller waits no longer than its limit");

        // 第二个操作只执行了 2 秒，并没有卡住：后来者应当等它，而不是立即失败
        let third = run(Duration::from_secs(10), hang().1);
        tokio::task::yield_now().await;
        drop(second_done);
        assert_eq!(third.await.unwrap(), Ok(()));
    }

    /// 整个卷卡住时，每次访问的往往是不同的文件：它们合起来也不能占满所有空位。
    #[tokio::test]
    async fn a_hung_volume_cannot_use_up_the_pool() {
        let pool = Pool::new(16);
        let mut releases = vec![];
        let mut errors = vec![];
        for i in 0..32 {
            let (release, op) = hang();
            releases.push(release);
            errors.push(pool.run(Path::new(&format!("/Volumes/hung/project-{i}/file")), Duration::from_millis(5), MAX_PER_PATH, op).await.unwrap_err());
        }
        assert_eq!(errors.last(), Some(&BlockingError::Unresponsive), "{errors:?}");
        for healthy in ["/Volumes/other/file", "/Users/me/file"] {
            assert_eq!(pool.run(Path::new(healthy), GIVE_UP, MAX_PER_PATH, |_| "ok").await, Ok("ok"), "{healthy}");
        }
        drop(releases);
        eventually("the volume did not recover", || pool.in_flight.lock().unwrap().is_empty()).await;
        assert_eq!(pool.run(Path::new("/Volumes/hung/file"), GIVE_UP, MAX_PER_PATH, |_| "back").await, Ok("back"));
    }

    #[test]
    fn volumes_and_protected_folders_are_separate_areas() {
        for (path, expected) in [
            ("/Volumes/disk/a/b/c", "/Volumes/disk"),
            ("/Volumes/disk", "/Volumes/disk"),
            ("/Users/me/Documents/project/src", "/Users/me/Documents"),
            ("/Users/me/dev/project", "/Users/me/dev"),
            ("/tmp", "/tmp"),
        ] {
            assert_eq!(area(Path::new(path)), Path::new(expected), "{path}");
        }
    }

    #[tokio::test]
    async fn exclusive_operations_on_one_path_never_overlap() {
        let pool = Pool::new(8);
        let (active, overlaps) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let calls = (0..6).map(|_| {
            let (pool, active, overlaps) = (pool.clone(), active.clone(), overlaps.clone());
            tokio::spawn(async move {
                pool.run(Path::new("/session"), GIVE_UP, 1, move |_| {
                    overlaps.fetch_add(active.fetch_add(1, Ordering::SeqCst), Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    active.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            })
        });
        for call in futures::future::join_all(calls).await {
            assert_eq!(call.unwrap(), Ok(()));
        }
        assert_eq!(overlaps.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn abandoned_operations_observe_cancellation() {
        let pool = Pool::new(4);
        let until_cancelled = |seen: mpsc::Sender<bool>| {
            move |token: &CancellationToken| {
                let started = Instant::now();
                while !token.is_cancelled() && started.elapsed() < GIVE_UP {
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = seen.send(token.is_cancelled());
            }
        };
        // 超时
        let (seen, timed_out) = mpsc::channel();
        let _ = pool.run(Path::new("/t"), SHORT, MAX_PER_PATH, until_cancelled(seen)).await;
        // 调用方 future 被丢弃（HTTP 客户端断开、会话中止）
        let (seen, dropped) = mpsc::channel();
        let op = until_cancelled(seen);
        let caller = tokio::spawn({
            let pool = pool.clone();
            async move { pool.run(Path::new("/d"), GIVE_UP * 2, MAX_PER_PATH, op).await }
        });
        eventually("operation did not start", || pool.in_flight.lock().unwrap().iter().any(|op| op.path == Path::new("/d"))).await;
        caller.abort();
        let _ = caller.await;
        eventually("operations did not stop", || pool.in_flight.lock().unwrap().is_empty()).await;
        assert_eq!((timed_out.try_recv(), dropped.try_recv()), (Ok(true), Ok(true)));
    }

    #[tokio::test]
    async fn panicking_operation_is_an_error_and_releases_its_slot() {
        let pool = Pool::new(1);
        assert_eq!(pool.run(Path::new("/p"), GIVE_UP, MAX_PER_PATH, |_| -> () { panic!("test panic") }).await, Err(BlockingError::Panicked));
        assert_eq!(pool.run(Path::new("/p"), GIVE_UP, MAX_PER_PATH, |_| ()).await, Ok(()));
    }

    /// 只有一个 worker 时，持久化回调阻塞期间其它任务仍要推进。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn in_place_keeps_other_tasks_running() {
        let (release, wait) = mpsc::channel::<()>();
        let blocked = tokio::spawn(async move { in_place(move || wait.recv_timeout(GIVE_UP).is_ok()) });
        tokio::time::sleep(SHORT).await;
        let other = tokio::spawn(async move { release.send(()).is_ok() });
        assert!(blocked.await.unwrap(), "no other task could run while the callback was blocked");
        assert!(other.await.unwrap());
    }

    #[tokio::test]
    async fn in_place_runs_inline_on_a_current_thread_runtime() {
        assert_eq!(in_place(|| 7), 7);
        assert_eq!(run_in_place(Path::new("/inline"), SHORT, |_| 7), Ok(7));
    }

    #[test]
    fn in_place_works_outside_a_runtime() {
        assert_eq!(in_place(|| 7), 7);
        assert_eq!(run_in_place(Path::new("/outside"), SHORT, |_| 7), Ok(7));
    }

    /// 同步代码的限时版本：只有一个 worker 时也能按时返回，期间其它任务继续推进，恢复之后照常可用。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn run_in_place_gives_up_on_a_hung_path() {
        let (path, limit) = (Path::new("/run-in-place"), GIVE_UP / 3);
        assert_eq!(tokio::spawn(async { run_in_place(path, GIVE_UP, |_| 7) }).await.unwrap(), Ok(7));
        let (release, op) = hang();
        let started = Instant::now();
        let blocked = tokio::spawn(async move { run_in_place(path, limit, op) });
        tokio::time::sleep(SHORT).await;
        assert!(started.elapsed() < limit, "other tasks waited for the hung path");
        assert_eq!(blocked.await.unwrap(), Err(BlockingError::TimedOut(limit)));
        assert!(started.elapsed() < GIVE_UP, "waited for the stuck operation");
        assert_eq!(tokio::spawn(async { run_in_place(path, GIVE_UP, |_| 7) }).await.unwrap(), Err(BlockingError::Unresponsive));
        drop(release);
        eventually("the path did not recover", || run_in_place(path, GIVE_UP, |_| 7) == Ok(7)).await;
    }

    /// 进程退出时，等在卡住路径上的同步代码立即返回，而不是等满时限或 panic。
    #[test]
    fn run_in_place_ends_with_the_runtime() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_time().build().unwrap();
        let (release, hung) = hang();
        let ((started, is_started), (done, result)) = (mpsc::channel(), mpsc::channel());
        runtime.spawn(async move {
            let op = move |token: &CancellationToken| {
                started.send(()).unwrap();
                hung(token)
            };
            let _ = done.send(run_in_place(Path::new("/runtime-shutdown"), GIVE_UP * 10, op));
        });
        is_started.recv_timeout(GIVE_UP).unwrap();
        runtime.shutdown_background();
        assert_eq!(result.recv_timeout(GIVE_UP / 2), Ok(Err(BlockingError::TimedOut(GIVE_UP * 10))));
        drop(release);
    }
}
