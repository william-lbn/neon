#![cfg(all(target_os = "linux", not(target_env = "uclibc")))]

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Instant;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::wait::{Id, WaitPidFlag, waitid};
use nix::unistd::{Pid, pipe2};
use tokio::runtime::{Builder, Runtime};

use super::*;

// 每个用例使用自己的 PID 槽和短命 shell。只用内建命令，不在后台派生其他进程。
fn runtime() -> Result<Runtime> {
    Ok(Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?)
}

fn shell(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn observe(
    child: Child,
    original: Option<File>,
    slot: &'static AtomicU32,
    limit: Duration,
) -> Result<Vec<u8>> {
    let id = Id::Pid(Pid::from_raw(child.id() as i32));
    let result = collect(child, original, slot, limit);
    assert_eq!(slot.load(Ordering::SeqCst), 0);
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG;
    assert_eq!(waitid(id, flags), Err(nix::errno::Errno::ECHILD));
    result
}

fn unconfirmed(result: Result<Vec<u8>>) {
    let error = result.unwrap_err();
    assert!(error.is::<super::super::LaunchUnconfirmed>(), "{error:#}");
}

#[test]
fn returns_exact_bytes_through_the_stdout_limit() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let limit = Duration::from_secs(2);
    let child = shell(r"printf '\000'; printf '\377'; printf '%4094s' x").spawn()?;
    let mut expected = vec![b' '; 4096];
    expected[0] = 0;
    expected[1] = 255;
    expected[4095] = b'x';
    assert_eq!(observe(child, None, &SLOT, limit)?, expected);

    let child = shell(r"printf '%4097s' x").spawn()?;
    unconfirmed(observe(child, None, &SLOT, limit));
    Ok(())
}

#[test]
fn nonzero_after_both_eofs_never_discloses_stdout() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let child = shell("printf sync_private_canary; exit 17").spawn()?;
    let error = observe(child, None, &SLOT, Duration::from_secs(2)).unwrap_err();
    assert!(!error.is::<super::super::LaunchUnconfirmed>());
    assert!(!format!("{error:#} {error:?}").contains("sync_private_canary"));
    Ok(())
}

#[test]
fn invalid_stderr_wins_over_otherwise_valid_stdout_and_exit() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    // 普通 stderr 的首行不可解码。没有已完成的日志组，不向 libtest 的 stderr 写载荷。
    for status in [0, 17] {
        let child = shell(r#"printf '0/'; printf '\377\n' >&2; printf 'AB\n'; exit "$1""#)
            .arg("sync")
            .arg(status.to_string())
            .spawn()?;
        unconfirmed(observe(child, None, &SLOT, Duration::from_secs(2)));
    }
    Ok(())
}

#[test]
fn drains_oversized_stdout_through_kernel_eof_before_rejection() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC)?;
    let capacity = fcntl(&writer, FcntlArg::F_GETPIPE_SZ)?;
    let for_child = reader.try_clone()?;
    let directory = tempfile::tempdir()?;
    let marker = directory.path().join("sent");
    // 总量大于内核缓冲区和 4096 字节。只有每次写入均成功，子进程才会留下尾标记。
    let mut child = shell(
        r#"i=0
        while [ "$i" -lt "$1" ]; do
            printf '%4096s' x || exit 29
            i=$((i+1))
        done
        printf complete > "$2""#,
    )
    .arg("sync")
    .arg((capacity / 4096 + 4).to_string())
    .arg(&marker)
    .stdout(Stdio::from(writer))
    .spawn()?;
    child.stdout = Some(for_child.into());

    // 保留读端副本但绝不代读。即使错误实现提前关闭，SIGPIPE 也不能伪造排空成功。
    let (done, finished) = channel();
    let observer = std::thread::spawn(move || -> Result<()> {
        if finished.recv_timeout(Duration::from_secs(5)).is_err() {
            // 仅在用例已失败时解除写满阻塞，允许原 shell 退出，随后仍报错。
            // Tokio 可能已将共享读端设为非阻塞，短暂 EAGAIN 仍需继续等下一批。
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut buf = [0; 8192];
            while Instant::now() < deadline {
                let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
                if poll(&mut fds, 100u16)? == 0 {
                    continue;
                }
                match nix::unistd::read(&reader, &mut buf) {
                    Ok(0) => break,
                    Ok(_) | Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            anyhow::bail!("sync stdout was not drained while the child was running");
        }
        let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        assert_eq!(poll(&mut fds, 0u16)?, 1);
        assert_eq!(fds[0].revents(), Some(PollFlags::POLLHUP));
        Ok(())
    });
    let result = observe(child, None, &SLOT, Duration::from_secs(2));
    let _ = done.send(());
    observer.join().unwrap()?;
    assert_eq!(std::fs::read(marker)?, b"complete");
    unconfirmed(result);
    Ok(())
}

// 观察端保留写端直至 collect 返回。看门线程若先超时，关闭写端解除阻塞，但禁止通过。
fn held_writer(
    child: Child,
    original: Option<File>,
    writer: OwnedFd,
    slot: &'static AtomicU32,
) -> Result<()> {
    let (done, finished) = channel();
    let guard = std::thread::spawn(move || {
        let outcome = finished.recv_timeout(Duration::from_secs(5));
        drop(writer);
        outcome
    });
    let limit = Duration::from_millis(100);
    let started = Instant::now();
    let result = observe(child, original, slot, limit);
    let _ = done.send(());
    guard
        .join()
        .unwrap()
        .context("sync EOF cutoff not enforced")?;
    assert!(started.elapsed() >= limit);
    unconfirmed(result);
    Ok(())
}

#[test]
fn retained_root_stderr_writer_prevents_confirmation() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC)?;
    let child = shell(r"printf '0/AB\n'")
        .stderr(Stdio::from(writer.try_clone()?))
        .spawn()?;
    held_writer(child, Some(File::from(reader)), writer, &SLOT)
}

#[test]
fn retained_plain_stderr_writer_prevents_confirmation() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC)?;
    let mut child = shell(r"printf '0/AB\n'")
        .stderr(Stdio::from(writer.try_clone()?))
        .spawn()?;
    child.stderr = Some(reader.into());
    held_writer(child, None, writer, &SLOT)
}

#[test]
fn retained_stdout_writer_prevents_confirmation_after_nonzero_exit() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC)?;
    let mut child = shell("printf partial; exit 17")
        .stdout(Stdio::from(writer.try_clone()?))
        .spawn()?;
    child.stdout = Some(reader.into());
    held_writer(child, None, writer, &SLOT)
}

#[test]
fn original_stderr_requires_a_readable_pipe_and_real_eof() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let limit = Duration::from_secs(2);
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC)?;
    let child = shell(r"printf '0/F\n'")
        .stderr(Stdio::from(writer))
        .spawn()?;
    assert_eq!(
        observe(child, Some(File::from(reader)), &SLOT, limit)?,
        b"0/F\n"
    );

    // 写端不能当读端，另一端已关闭时 poll 返回错误，也不能视作 EOF。
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC)?;
    drop(reader);
    let child = shell("exit 0").stderr(Stdio::null()).spawn()?;
    unconfirmed(observe(child, Some(File::from(writer)), &SLOT, limit));
    Ok(())
}

#[test]
fn eof_budget_does_not_expire_while_sync_is_active() -> Result<()> {
    static SLOT: AtomicU32 = AtomicU32::new(0);
    let rt = runtime()?;
    let _entered = rt.enter();
    let limit = Duration::from_millis(250);
    let mut child = shell(r"read token || exit 23; printf '0/AB\n'")
        .stdin(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let mut input = child.stdin.take().unwrap();
    let (done, finished) = channel();
    let release = std::thread::spawn(move || -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while SLOT.load(Ordering::SeqCst) != pid {
            ensure!(Instant::now() < deadline, "sync PID was not published");
            std::thread::yield_now();
        }
        // 以实际 PID 登记为起点。确认两倍 EOF 窗口内没有提早返回，再允许原子进程退出。
        assert_eq!(
            finished.recv_timeout(limit * 2),
            Err(RecvTimeoutError::Timeout)
        );
        assert_eq!(SLOT.load(Ordering::SeqCst), pid);
        input.write_all(b"continue\n")?;
        Ok(())
    });
    let result = observe(child, None, &SLOT, limit);
    let _ = done.send(());
    release.join().unwrap()?;
    assert_eq!(result?, b"0/AB\n");
    Ok(())
}
