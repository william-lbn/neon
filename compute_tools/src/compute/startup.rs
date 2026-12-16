//! 只管理本次直接派生的 Postmaster。子进程退出、回收和日志 EOF 分别确认。
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::time::timeout;

use super::PostgresHandle;
use crate::pg_helpers::wait_for_postgres_by;

// 转发来自 signal_hook 的消费线程或 HTTP 线程，不在异步信号处理函数中拿锁。
// 发送、try_wait 回收和注销必须在同一临界区。不能拿着锁等待 PG 或日志退出。
static SIGNAL_GATE: Mutex<()> = Mutex::new(());
const STOP_LIMIT: Duration = Duration::from_secs(5);
const LOG_LIMIT: Duration = Duration::from_secs(5);

pub(super) fn forward(slot: &AtomicU32) {
    forward_to(slot, |pid| {
        let _ = kill(pid, Signal::SIGINT);
    });
}

fn forward_to(slot: &AtomicU32, deliver: impl FnOnce(Pid)) {
    let _guard = SIGNAL_GATE.lock().unwrap();
    let pid = slot.load(Ordering::SeqCst);
    if let Ok(pid) = i32::try_from(pid)
        && pid > 1
    {
        deliver(Pid::from_raw(pid));
    }
}

#[derive(Debug, thiserror::Error)]
#[error("postmaster launch unconfirmed")]
pub(super) struct LaunchUnconfirmed;

pub(super) struct Postmaster {
    child: Child,
    ownership_unknown: bool,
    // 预热进程没有登记。注销后保留 Child 的缓存状态，不再操作后来者的槽。
    slot: Option<&'static AtomicU32>,
}

impl Postmaster {
    pub(super) fn new(child: Child, slot: Option<&'static AtomicU32>) -> Self {
        if let Some(pid) = slot {
            let _guard = SIGNAL_GATE.lock().unwrap();
            pid.store(child.id(), Ordering::SeqCst);
        }
        Self {
            child,
            slot,
            ownership_unknown: false,
        }
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    fn retire_locked(&mut self) {
        if let Some(slot) = self.slot.take() {
            let _ = slot.compare_exchange(self.id(), 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    fn probe(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let _guard = SIGNAL_GATE.lock().unwrap();
        if self.ownership_unknown {
            return Err(std::io::Error::other("postmaster ownership unknown"));
        }
        let result = self.child.try_wait();
        self.ownership_unknown = result.is_err();
        if !matches!(result, Ok(None)) {
            // 一旦状态不明，停止转发；不可再凭同一个数字 PID 猜测归属。
            self.retire_locked();
        }
        result
    }

    fn ready(&mut self, data: &Path) -> Result<()> {
        wait_for_postgres_by(data, self.id(), || self.probe())
    }

    pub(super) fn stop(&mut self) -> Result<ExitStatus> {
        {
            let _guard = SIGNAL_GATE.lock().unwrap();
            self.retire_locked();
            anyhow::ensure!(!self.ownership_unknown, "postmaster ownership unknown");
            // 之前的就绪轮询可能已回收子进程。已缓存状态绝不能再发信号。
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            let pid = i32::try_from(self.id())?;
            anyhow::ensure!(pid > 1, "invalid postmaster pid");
            if let Err(error) = kill(Pid::from_raw(pid), Signal::SIGQUIT) {
                if let Some(status) = self.child.try_wait()? {
                    return Ok(status);
                }
                return Err(error).context("postmaster shutdown unconfirmed");
            }
        }

        // 不升级为 SIGKILL，不以等待超时冒充退出。没有退出证明禁止后续同步。
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if started.elapsed() >= STOP_LIMIT {
                bail!("postmaster exit unconfirmed after SIGQUIT");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn wait(&mut self) -> std::io::Result<ExitStatus> {
        // Linux 正常运行期间阻塞等待但不取走退出状态，保证信号转发仍可用。
        // 非 Linux 或内核不支持 waitid 时，仍由短锁内的原 Child 完成回收。
        #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
        {
            use nix::sys::wait::{Id, WaitPidFlag, waitid};

            let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
            let pid = Pid::from_raw(self.id() as i32);
            while matches!(waitid(Id::Pid(pid), flags), Err(nix::errno::Errno::EINTR)) {}
        }
        loop {
            if let Some(status) = self.probe()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

pub(super) fn prewarm_data(base: &str) -> Result<String> {
    use std::os::unix::fs::DirBuilderExt;

    // 每次独占新建同级目录。不得复用或预先移除上一次未确认退出的目录。
    let base = Path::new(base);
    let name = base
        .file_name()
        .and_then(|p| p.to_str())
        .context("invalid PGDATA")?;
    let path = base.with_file_name(format!("{name}.warmup.{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(path
        .to_str()
        .context("invalid prewarm directory")?
        .to_owned())
}

pub(super) fn prewarm(child: Child, data: &Path) -> Result<()> {
    let mut pg = Postmaster::new(child, None);
    let ready = pg.ready(data);
    let stopped = pg.stop();
    if let Err(error) = ready {
        if let Err(reason) = stopped {
            tracing::error!(%reason, "prewarm postmaster cleanup unconfirmed");
        }
        return Err(error);
    }
    stopped?;
    Ok(())
}

pub(super) mod sync;

// 限制进程退出后继续等待管道的时间。取消或丢掉句柄都不能当成已读到 EOF。
async fn finish_reader<T>(
    task: &mut tokio::task::JoinHandle<Result<T>>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    limit: Duration,
    label: &'static str,
) -> Result<T> {
    match timeout(limit, &mut *task).await {
        Ok(joined) => joined.with_context(|| format!("{label} task failed"))?,
        Err(_) => {
            if let Some(stop) = cancel {
                stop.cancel();
            } else {
                task.abort();
            }
            if timeout(Duration::from_secs(1), task).await.is_err() {
                bail!("{label} collector termination unconfirmed");
            }
            bail!("{label} EOF unconfirmed");
        }
    }
}

impl PostgresHandle {
    /// 断言失败、取消或提前返回时，只收回原 Child。取消日志绝不作为正常 EOF。
    #[cfg(test)]
    pub(crate) fn abort_hba_fixture(mut self) {
        if self.postgres.stop().is_err() {
            eprintln!("DSGA failure fixture retained: HBA child exit unconfirmed");
        }
        if let Some(stop) = &self.stop_logs {
            stop.cancel();
        }
        self.log_collector.abort();
    }

    /// pg_ctl 只确认停库。原 Child、PID 登记和 stderr 须分别确认后才能重启。
    #[cfg(test)]
    pub(crate) async fn finish_hba_fixture(
        &mut self,
        mut pg: crate::dsg_roles::tests::cluster::Cluster,
    ) -> Result<crate::dsg_roles::tests::cluster::Cluster> {
        let pg = tokio::task::spawn_blocking(move || -> Result<_> {
            pg.stop()?;
            Ok(pg)
        })
        .await??;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.postgres.probe()? {
                break status;
            }
            anyhow::ensure!(started.elapsed() < STOP_LIMIT, "HBA child not reaped");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        finish_reader(
            &mut self.log_collector,
            self.stop_logs.as_ref(),
            LOG_LIMIT,
            "HBA postmaster log",
        )
        .await?;
        anyhow::ensure!(status.success(), "HBA postmaster exit status");
        Ok(pg)
    }

    pub(super) fn ready(&mut self, data: &Path) -> Result<()> {
        self.postgres.ready(data)
    }

    /// PG 活跃时沿用原等待策略。子进程退出后才限制日志 EOF 等待。
    pub(super) fn finish_running(self) -> Result<ExitStatus> {
        self.finish_running_with_limit(LOG_LIMIT)
    }

    fn finish_running_with_limit(mut self, limit: Duration) -> Result<ExitStatus> {
        tracing::info!(postmaster_pid = %self.postgres.id(), "waiting for Postgres to exit");
        let status = self.postgres.wait().context("postmaster wait failed");
        // wait 失败也要收尾。只记进程状态，不输出日志内容或底层连接参数。
        let logs = tokio::runtime::Handle::current().block_on(finish_reader(
            &mut self.log_collector,
            self.stop_logs.as_ref(),
            limit,
            "postmaster log",
        ));
        if let Ok(exit) = &status
            && logs.is_err()
        {
            tracing::error!(%exit, "postmaster log completion unconfirmed");
        }
        let status = status?;
        logs?;
        Ok(status)
    }

    pub(super) fn finish_failed(self) -> Result<()> {
        self.finish_failed_with_limit(LOG_LIMIT)
    }

    fn finish_failed_with_limit(mut self, limit: Duration) -> Result<()> {
        let stopped = self.postgres.stop();
        // 即使 PG 收尾失败也要处理日志任务。取消只表示停止收集，不能替代 EOF。
        let logs = tokio::runtime::Handle::current().block_on(finish_reader(
            &mut self.log_collector,
            self.stop_logs.as_ref(),
            limit,
            "postmaster log",
        ));
        if let Err(reason) = &logs {
            tracing::error!(%reason, "postmaster log cleanup failed");
        }
        stopped?;
        logs
    }
}

#[cfg(test)]
mod tests;
