use std::fs::{File, write};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;

use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::pg_helpers::{handle_original_postgres_logs_until, handle_postgres_logs};

fn runtime() -> Result<Runtime> {
    Ok(Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?)
}

// 只运行测试自己的单个 shell 子进程。先确认信号处理已安装，再让它等待管道。
// 不 fork 孙进程，不依赖固定睡眠。测试提前失败关闭 stdin 时子进程也会退出。
fn running() -> Result<Child> {
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            "trap 'exit 17' QUIT; trap 'exit 18' INT; printf r; read line",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut ready = [0];
    child.stdout.take().unwrap().read_exact(&mut ready)?;
    assert_eq!(ready, [b'r']);
    Ok(child)
}

#[cfg(target_os = "linux")]
fn reaped(pid: u32) {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};

    let id = Id::Pid(Pid::from_raw(pid as i32));
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG;
    assert_eq!(waitid(id, flags), Err(nix::errno::Errno::ECHILD));
}

#[test]
fn unexpected_exit_keeps_status_and_does_not_touch_successor() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let data = tempfile::tempdir()?;
    let child = Command::new("/bin/sh").args(["-c", "exit 7"]).spawn()?;
    let mut pg = Postmaster::new(child, Some(&SLOT));
    let err = pg.ready(data.path()).unwrap_err();
    assert!(err.to_string().contains("exit status: 7"));
    assert_eq!(SLOT.load(Ordering::SeqCst), 0);
    let mut next = Postmaster::new(running()?, Some(&SLOT));
    assert_eq!(pg.stop()?.code(), Some(7));
    assert_eq!(SLOT.load(Ordering::SeqCst), next.id());
    assert!(next.probe()?.is_none());
    assert_eq!(next.stop()?.code(), Some(17));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn failed_ready_reaps_only_original_and_finishes_logs() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let data = tempfile::tempdir()?;
    let mut other = Postmaster::new(running()?, None);
    let mut pg = running()?;
    let pid = pg.id();
    write(
        data.path().join("postmaster.pid"),
        format!("{}\nready\n", other.id()),
    )?;
    let logs = handle_postgres_logs(pg.stderr.take().unwrap());
    let finished = logs.abort_handle();
    let mut handle = PostgresHandle {
        root_registered: false,
        postgres: Postmaster::new(pg, Some(&SLOT)),
        log_collector: logs,
        stop_logs: None,
    };
    let err = handle.ready(data.path()).unwrap_err();
    assert!(err.to_string().contains("does not belong"));
    assert_eq!(SLOT.load(Ordering::SeqCst), pid);
    handle.finish_failed()?;
    reaped(pid);
    assert_eq!(SLOT.load(Ordering::SeqCst), 0);
    assert!(finished.is_finished());
    assert!(other.probe()?.is_none());
    assert_eq!(other.stop()?.code(), Some(17));
    Ok(())
}

#[test]
fn prewarm_never_reuses_old_data() -> Result<()> {
    let data = tempfile::tempdir()?;
    let previous = data.path().join("pg.warmup");
    std::fs::create_dir(&previous)?;
    write(previous.join("retained"), b"keep")?;
    let base = data.path().join("pg");
    let first = prewarm_data(base.to_str().unwrap())?;
    write(Path::new(&first).join("retained"), b"pending")?;
    let next = prewarm_data(base.to_str().unwrap())?;
    assert_ne!(first, next);
    assert!(Path::new(&next).is_dir() && !base.exists());
    assert_eq!(std::fs::read(previous.join("retained"))?, b"keep");
    assert_eq!(
        std::fs::read(Path::new(&first).join("retained"))?,
        b"pending"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn prewarm_reaps_after_watch_failure_and_after_ready() -> Result<()> {
    let data = tempfile::tempdir()?;
    let pg = running()?;
    let pid = pg.id();
    let failure = prewarm(pg, &data.path().join("absent")).unwrap_err();
    assert!(failure.downcast_ref::<notify::Error>().is_some());
    reaped(pid);
    let pg = running()?;
    let pid = pg.id();
    write(
        data.path().join("postmaster.pid"),
        format!("{pid}\nready\n"),
    )?;
    prewarm(pg, data.path())?;
    reaped(pid);
    Ok(())
}

#[test]
fn ready_rechecks_the_child_and_propagates_wait_failure() -> Result<()> {
    let data = tempfile::tempdir()?;
    let mut pg = running()?;
    let pid = pg.id();
    write(
        data.path().join("postmaster.pid"),
        format!("{pid}\nready\n"),
    )?;
    let mut calls = 0;
    let failure = wait_for_postgres_by(data.path(), pid, || {
        calls += 1;
        if calls == 1 {
            return pg.try_wait();
        }
        // 关闭测试管道，模拟在读取 ready 时退出。
        drop(pg.stdin.take());
        pg.wait().map(Some)
    })
    .unwrap_err();
    assert!(failure.to_string().contains("Postgres exited unexpectedly"));
    assert_eq!(calls, 2);
    let failure = wait_for_postgres_by(data.path(), pid, || {
        Err(std::io::Error::from_raw_os_error(nix::libc::ECHILD))
    })
    .unwrap_err();
    assert_eq!(
        failure
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .raw_os_error(),
        Some(nix::libc::ECHILD)
    );
    Ok(())
}

#[test]
fn delivery_and_reaping_share_one_critical_section() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let mut pg = Postmaster::new(running()?, Some(&SLOT));
    let pid = pg.id();
    let (selected, picked) = channel();
    let (resume, suspended) = channel();
    std::thread::scope(|threads| -> Result<()> {
        let delivery = threads.spawn(move || {
            forward_to(&SLOT, |target| {
                selected.send(target).unwrap();
                suspended.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        });
        assert_eq!(
            picked.recv_timeout(Duration::from_secs(5))?.as_raw(),
            pid as i32
        );
        let close = threads.spawn(move || pg.stop());
        // 转发线程已读出 PID 但尚未投递。此时回收不得越过选中目标的线程。
        assert!(SIGNAL_GATE.try_lock().is_err());
        assert_eq!(SLOT.load(Ordering::SeqCst), pid);
        resume.send(())?;
        delivery.join().unwrap();
        assert_eq!(close.join().unwrap()?.code(), Some(17));
        Ok(())
    })?;
    forward_to(&SLOT, |_| panic!("forwarded a reaped PID"));
    Ok(())
}

#[test]
fn normal_exit_still_accepts_fast_shutdown() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let data = tempfile::tempdir()?;
    let mut pg = Postmaster::new(running()?, Some(&SLOT));
    write(
        data.path().join("postmaster.pid"),
        format!("{}\nready\n", pg.id()),
    )?;
    pg.ready(data.path())?;
    // 只持有本用例的管道写端。若 shell 忽略 SIGINT，超时关闭写端让 read 退出，
    // 仍由原 pg.wait 回收。超时本身必须失败，不能把 EOF 误认成快速关闭成功。
    let input = pg.child.stdin.take().unwrap();
    let (done, finished) = channel();
    let watchdog = std::thread::spawn(move || {
        let outcome = finished.recv_timeout(Duration::from_secs(5));
        drop(input);
        outcome
    });
    forward(&SLOT);
    let status = pg.wait();
    let _ = done.send(());
    watchdog
        .join()
        .unwrap()
        .context("fast shutdown did not finish before stdin cutoff")?;
    assert_eq!(status?.code(), Some(18));
    assert_eq!(SLOT.load(Ordering::SeqCst), 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn root_writer_without_eof_cannot_authorize_cleanup() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let (reader, writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    let stop = CancellationToken::new();
    let logs = handle_original_postgres_logs_until(File::from(reader), stop.clone());
    let finished = logs.abort_handle();
    let pg = Postmaster::new(running()?, Some(&SLOT));
    let pid = pg.id();
    let handle = PostgresHandle {
        root_registered: true,
        postgres: pg,
        log_collector: logs,
        stop_logs: Some(stop.clone()),
    };
    let failure = handle
        .finish_failed_with_limit(Duration::from_millis(5))
        .unwrap_err();
    assert!(failure.to_string().contains("EOF unconfirmed"));
    assert!(stop.is_cancelled() && finished.is_finished());
    reaped(pid);
    assert_eq!(SLOT.load(Ordering::SeqCst), 0);
    drop(writer);
    Ok(())
}

#[test]
fn log_error_or_cancelled_task_is_not_eof() -> Result<()> {
    let rt = runtime()?;
    let _entered = rt.enter();
    let failed = tokio::spawn(async { Err(anyhow::anyhow!("log read failed")) });
    let cancelled = tokio::spawn(std::future::pending::<Result<()>>());
    cancelled.abort();
    for (task, message) in [(failed, "log read failed"), (cancelled, "log task failed")] {
        let handle = PostgresHandle {
            root_registered: false,
            postgres: Postmaster::new(running()?, None),
            log_collector: task,
            stop_logs: None,
        };
        let failure = handle.finish_failed().unwrap_err();
        assert!(failure.to_string().contains(message));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn original_pipe_reports_only_observed_eof() -> Result<()> {
    let (reader, writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    // 不向真实 stderr 输出负载，避免污染 118 独立的 libtest 结果流。
    drop(writer);
    let receipt = crate::dsg_pg_stderr::drain_original_pg_stderr(
        File::from(reader),
        CancellationToken::new(),
    )?;
    assert!(receipt.eof_observed);
    assert_eq!(receipt.received_bytes, 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn lost_child_ownership_disables_delivery_and_sync() -> Result<()> {
    use nix::sys::wait::waitpid;

    static SLOT: AtomicU32 = AtomicU32::new(0);
    let child = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn()?;
    let mut pg = Postmaster::new(child, Some(&SLOT));
    // 仅在测试中模拟先被其他等待者收走。之后不能靠裸 PID 补发退出请求。
    waitpid(Pid::from_raw(pg.id() as i32), None)?;
    assert_eq!(
        pg.probe().unwrap_err().raw_os_error(),
        Some(nix::libc::ECHILD)
    );
    assert_eq!(SLOT.load(Ordering::SeqCst), 0);
    assert!(
        pg.stop()
            .unwrap_err()
            .to_string()
            .contains("ownership unknown")
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn actual_timeout_reaps_live_child_before_sync() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let data = tempfile::tempdir()?;
    let mut pg = running()?;
    let pid = pg.id();
    let logs = handle_postgres_logs(pg.stderr.take().unwrap());
    let mut handle = PostgresHandle {
        root_registered: false,
        postgres: Postmaster::new(pg, Some(&SLOT)),
        stop_logs: None,
        log_collector: logs,
    };
    // 使用正式 60 秒时限，不替换时钟，不靠 sleep 制造竞态。
    let started = Instant::now();
    let failure = handle.ready(data.path()).unwrap_err();
    assert!(started.elapsed() >= Duration::from_secs(60));
    assert_eq!(
        failure.to_string(),
        "timed out while waiting for Postgres to start"
    );
    assert!(handle.postgres.probe()?.is_none());
    handle.finish_failed()?;
    assert_eq!(SLOT.load(Ordering::SeqCst), 0);
    reaped(pid);
    Ok(())
}

fn exiting(script: &str, task: tokio::task::JoinHandle<Result<()>>) -> Result<PostgresHandle> {
    let child = Command::new("/bin/sh").args(["-c", script]).spawn()?;
    Ok(PostgresHandle {
        root_registered: false,
        postgres: Postmaster::new(child, None),
        log_collector: task,
        stop_logs: None,
    })
}

#[test]
fn running_exit_requires_child_and_log_result() -> Result<()> {
    let rt = runtime()?;
    let _entered = rt.enter();
    for (script, code) in [("exit 0", 0), ("exit 17", 17)] {
        let handle = exiting(script, tokio::spawn(async { Ok(()) }))?;
        assert_eq!(handle.finish_running()?.code(), Some(code));
    }
    let failed = tokio::spawn(async { Err(anyhow::anyhow!("sink failed")) });
    let cancelled = tokio::spawn(std::future::pending::<Result<()>>());
    cancelled.abort();
    for (task, message) in [(failed, "sink failed"), (cancelled, "log task failed")] {
        let handle = exiting("exit 0", task)?;
        assert!(handle.finish_running().unwrap_err().to_string().contains(message));
    }
    Ok(())
}

#[test]
fn running_exit_cancellation_never_confirms_eof() -> Result<()> {
    let rt = runtime()?;
    let _entered = rt.enter();
    let stop = CancellationToken::new();
    let token = stop.clone();
    let task = tokio::spawn(async move {
        token.cancelled().await;
        Ok(())
    });
    let mut handle = exiting("exit 0", task)?;
    handle.stop_logs = Some(stop.clone());
    let err = handle.finish_running_with_limit(Duration::from_millis(10)).unwrap_err();
    assert!(stop.is_cancelled());
    assert!(err.to_string().contains("EOF unconfirmed"));
    Ok(())
}

#[test]
fn running_exit_failure_survives_late_configuration() {
    use crate::compute::ComputeState;
    use compute_api::responses::ComputeStatus;
    let mut state = ComputeState::new();
    let changed = std::sync::Condvar::new();
    state.set_status(ComputeStatus::Running, &changed);
    let mut reply = state.begin_configuration(&changed);
    state.terminate_flush_lsn = Some(utils::lsn::Lsn(11));
    state.fail_shutdown(&changed, "exit unconfirmed");
    state.set_status(ComputeStatus::Running, &changed);
    state.set_status(ComputeStatus::Terminated, &changed);
    state.set_failed_status(anyhow::anyhow!("late error"), &changed);
    assert_eq!(reply.try_recv().unwrap().status, ComputeStatus::Failed);
    assert_eq!(state.status, ComputeStatus::Failed);
    assert_eq!(state.error.as_deref(), Some("exit unconfirmed"));
    assert!(state.terminate_flush_lsn.is_none());
}

#[test]
fn primary_shutdown_cannot_register_another_root_pipe() {
    assert!(super::sync::check_shutdown_helper(true).is_err());
    assert!(super::sync::check_shutdown_helper(false).is_ok());
}

#[test]
fn managed_shutdown_rechecks_frozen_identity_and_mode() -> Result<()> {
    use crate::compute::ComputeNode;
    use compute_api::responses::{ComputeConfig, ComputeCtlConfig};
    use compute_api::spec::ComputeMode;

    let mut spec = crate::dsg_roles::tests::fixture();
    spec.mode = ComputeMode::Primary;
    let node = ComputeNode::new(
        crate::dsg_roles::tests::parameters(),
        ComputeConfig {
            spec: Some(spec),
            compute_ctl_config: ComputeCtlConfig {
                jwks: jsonwebtoken::jwk::JwkSet { keys: vec![] },
                tls: None,
            },
        },
    )?;
    let mut state = node.state.lock().unwrap();
    assert!(node.shutdown_spec(&state, true).is_err());
    state.postmaster_mode = Some(ComputeMode::Primary);
    let original = node.shutdown_spec(&state, true)?.clone();
    for root in [true, false] {
        let mut changed = original.clone();
        changed.spec.mode = ComputeMode::Replica;
        state.replace_spec(changed);
        assert!(node.shutdown_spec(&state, root).is_err());
        let mut changed = original.clone();
        changed.spec.dynamic_shared_buffers = None;
        state.replace_spec(changed);
        assert!(node.shutdown_spec(&state, root).is_err());
        let mut changed = original.clone();
        changed.timeline_id = "ffffffffffffffffffffffffffffffff".parse()?;
        state.replace_spec(changed);
        assert!(node.shutdown_spec(&state, root).is_err());
        let mut changed = original.clone();
        changed.spec.operation_uuid = Some("new-configuration".into());
        state.replace_spec(changed);
        assert!(node.shutdown_spec(&state, root).is_ok());
    }
    // 角色核对绝不授予原 Birth 之外的辅助进程权限。
    assert!(super::sync::check_shutdown_helper(true).is_err());
    Ok(())
}

#[test]
fn managed_shutdown_rejects_missing_or_zero_primary_lsn() {
    use crate::compute::ComputeNode;
    use compute_api::spec::ComputeMode::{Primary, Replica, Static};
    use utils::lsn::Lsn;

    for lsn in [None, Some(Lsn::INVALID), Some(Lsn(8))] {
        assert_eq!(
            ComputeNode::verify_shutdown_lsn(Primary, lsn).is_ok(),
            lsn == Some(Lsn(8))
        );
        for mode in [Replica, Static(Lsn(8))] {
            assert_eq!(
                ComputeNode::verify_shutdown_lsn(mode, lsn).is_ok(),
                lsn.is_none()
            );
        }
    }
}
