//! PostgreSQL --sync-safekeepers 是独立的辅助进程。退出、两个读端 EOF 和 LSN 必须同时成立。
use std::process::Child;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use nix::sys::signal::{Signal, kill};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use utils::lsn::Lsn;

use super::{LOG_LIMIT, LaunchUnconfirmed, Postmaster, forward_to};

static OWNER: Mutex<()> = Mutex::new(());
const MAX_OUTPUT: usize = 4096;

pub(in crate::compute) fn claim() -> Result<std::sync::MutexGuard<'static, ()>> {
    // 独占从登记前到本次完整回收。信号转发绝不等待这个锁。
    OWNER
        .try_lock()
        .map_err(|_| anyhow::anyhow!("safekeeper sync already active or ownership lost"))
        .context(LaunchUnconfirmed)
}

pub(in crate::compute) fn terminate(slot: &AtomicU32) {
    forward_to(slot, |pid| {
        let _ = kill(pid, Signal::SIGTERM);
    });
}

pub(in crate::compute) fn run(
    child: Child,
    original: Option<std::fs::File>,
    slot: &'static AtomicU32,
) -> Result<Lsn> {
    let data = collect(child, original, slot, LOG_LIMIT)?;
    parse(&data).context(LaunchUnconfirmed)
}

fn parse(data: &[u8]) -> Result<Lsn> {
    // walproposer 成功时输出一行 %X/%X\n。先检查行尾和字段宽度，禁止隐式裁剪空白。
    let raw = data.strip_suffix(b"\n").context("sync LSN line missing")?;
    let line = std::str::from_utf8(raw).context("invalid sync LSN encoding")?;
    let (hi, lo) = line.split_once('/').context("sync LSN separator missing")?;
    ensure!(
        [hi, lo]
            .into_iter()
            .all(|part| (1..=8).contains(&part.len())
                && part.bytes().all(|ch| ch.is_ascii_hexdigit())),
        "invalid sync LSN"
    );
    Ok(Lsn::from_str(line)?)
}

async fn drain(reader: std::process::ChildStdout) -> Result<Vec<u8>> {
    let mut stream = tokio::process::ChildStdout::from_std(reader)?;
    let mut chunk = [0; MAX_OUTPUT];
    let mut data = Vec::with_capacity(MAX_OUTPUT);
    let mut overflow = false;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        // 超限后继续读到 EOF。过早关闭会改变子进程看到的管道状态。
        overflow |= n > MAX_OUTPUT - data.len();
        if !overflow {
            data.extend_from_slice(&chunk[..n]);
        }
    }
    ensure!(!overflow, "sync stdout too large");
    Ok(data)
}

fn collect(
    child: Child,
    original: Option<std::fs::File>,
    slot: &'static AtomicU32,
    limit: Duration,
) -> Result<Vec<u8>> {
    let mut pg = Postmaster::new(child, Some(slot));
    let stop = CancellationToken::new();
    let (reader, mut logs) = match (pg.child.stdout.take(), original, pg.take_stderr()) {
        (Some(reader), Some(pipe), None) => {
            let logs = crate::pg_helpers::handle_original_postgres_logs_until(pipe, stop.clone());
            (reader, logs)
        }
        (Some(reader), None, Some(pipe)) => {
            let logs = crate::pg_helpers::handle_postgres_logs_until(pipe, stop.clone());
            (reader, logs)
        }
        _ => {
            if let Err(error) = pg.stop() {
                tracing::error!(%error, "sync cleanup unconfirmed after missing pipe");
            }
            return Err(anyhow::anyhow!("invalid sync pipes")).context(LaunchUnconfirmed);
        }
    };
    let mut output = tokio::spawn(drain(reader));

    // 两个读端先并发消费。沿用活跃同步原有等待策略，不能把单次重连时限当成同步时限。
    // 原 Child 在信号锁内回收并注销后才开始计算 EOF 窗口。失败时也必须处理两个读端。
    let status = pg.wait();
    let (output, logs) = tokio::runtime::Handle::current().block_on(async {
        tokio::join!(
            super::finish_reader(&mut output, None, limit, "sync stdout"),
            super::finish_reader(&mut logs, Some(&stop), limit, "sync stderr"),
        )
    });
    let status = status
        .context("sync wait failed")
        .context(LaunchUnconfirmed)?;
    logs.context(LaunchUnconfirmed)?;
    let data = output.context(LaunchUnconfirmed)?;
    // 两个 EOF 均确认且原进程已回收时，普通非零退出仍使用旧的重试预算。不得转储 stdout。
    ensure!(status.success(), "safekeeper sync exited with {status}");
    Ok(data)
}

pub(in crate::compute) fn check_shutdown_helper(root_registered: bool) -> Result<()> {
    ensure!(
        !root_registered,
        "primary shutdown requires final storage proof, Root registration retained"
    );
    Ok(())
}

pub(in crate::compute) fn allow_cleanup(has_postmaster: bool, reason: &anyhow::Error) -> bool {
    // 主进程句柄只能在准备阶段全部成功返回之后发布。并行任务出错或 join 失败时，
    // 另一个 spawn_blocking 可能仍在处理 PGDATA，甚至尚未登记辅助 PID。
    has_postmaster && !reason.is::<LaunchUnconfirmed>()
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn success_requires_one_complete_lsn_line() -> Result<()> {
        assert_eq!(parse(b"0/0\n")?, Lsn(0));
        assert_eq!(parse(b"FFFFFFFF/FFFFFFFF\n")?, Lsn(u64::MAX));
        assert_eq!(parse(b"1/2a\n")?, Lsn((1u64 << 32) | 42));
        for bad in [
            &b""[..],
            b"A",
            b"ABC\n",
            b"F/F",
            b"F/F\n\n",
            b"F/F\n0/0\n",
            b"F/+F\n",
            b" 0/0\n",
            b"0/0 \n",
            b"0/0\r\n",
            b"/7\n",
            b"7/\n",
            b"0/000000000\n",
            b"0/0/0\n",
            b"G/F\n",
            b"\xff/0\n",
        ] {
            assert!(parse(bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn preparation_failure_prevents_parallel_shutdown_sync() {
        let failure = anyhow::anyhow!("parallel preparation failed");
        assert!(!allow_cleanup(false, &failure));
        assert!(allow_cleanup(true, &failure));
        let unknown = failure.context(LaunchUnconfirmed).context("prepare PGDATA");
        assert!(!allow_cleanup(true, &unknown));
        assert!(!allow_cleanup(false, &unknown));
    }

    #[test]
    fn stderr_first_write_failure_survives_eof() -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let mut calls = 0;
        let lines = &b"2026-12-16 00:00:01 first\n2026-12-16 00:00:02 second\n"[..];
        let error = rt
            .block_on(crate::pg_helpers::handle_postgres_logs_async(lines, |_| {
                calls += 1;
                if calls == 1 {
                    return Err(std::io::Error::other("test write failed"));
                }
                Ok(())
            }))
            .unwrap_err();
        assert_eq!(calls, 2);
        assert_eq!(error.to_string(), "test write failed");
        Ok(())
    }

    #[test]
    fn sync_attempt_has_exclusive_owner() -> Result<()> {
        let held = claim()?;
        assert!(claim().unwrap_err().is::<LaunchUnconfirmed>());
        drop(held);
        drop(claim()?);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
