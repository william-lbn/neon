//! 原Rust创建的PG stderr及有界日志收集。此模块本身不授normal来源资格。
//! Root注册/原NativeFinal/原Child Wait与Kernel EOF是独立必需事实。

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use regex::Regex;

pub(crate) const PIPE_CAPACITY_BYTES: i32 = 64 * 1024;
const LINE_BYTES: usize = 16 * 1024;
const GROUP_BYTES: usize = 64 * 1024;
const READ_BYTES: usize = 8 * 1024;

/// 只由本构造器pipe2取得两个原端点；不能由raw fd号/路径/继承stdio补建。
#[cfg(target_os = "linux")]
pub(crate) struct OriginalPgStderr {
    reader: File,
    writer: OwnedFd,
    capacity: i32,
}

#[cfg(target_os = "linux")]
impl OriginalPgStderr {
    pub(crate) fn new() -> Result<Self> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let (reader, writer) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
        // 唯一创建期resize。注册之后原Rust代码不再改变容量；PG原filter另硬拒SET。
        let set = fcntl(&writer, FcntlArg::F_SETPIPE_SZ(PIPE_CAPACITY_BYTES))?;
        let get = fcntl(&writer, FcntlArg::F_GETPIPE_SZ)?;
        ensure!(set == PIPE_CAPACITY_BYTES && get == set, "new PG stderr capacity differs");
        Ok(Self { reader: File::from(reader), writer, capacity: get })
    }

    pub(crate) fn endpoints(&self) -> (&File, &OwnedFd) { (&self.reader, &self.writer) }

    pub(crate) fn capacity(&self) -> i32 { self.capacity }

    /// 报文只有固定版本和两个新pipe原端点，不能选择PID/路径/预算/nonce。
    /// 选择器不是来源证明；Root从同g原Compute lease及kernel peer独立认定。
    pub(crate) fn register_with_root(&self) -> Result<()> {
        use std::io::{IoSlice, IoSliceMut};
        use std::os::fd::{AsRawFd, AsFd};
        use nix::sys::socket::{socket, connect, getsockopt, setsockopt, recvmsg, sendmsg, AddressFamily, SockType, SockFlag, UnixAddr, MsgFlags, ControlMessage, sockopt};
        use nix::sys::time::{TimeVal, TimeValLike};
        let socket=socket(AddressFamily::Unix,SockType::SeqPacket,SockFlag::SOCK_CLOEXEC,None)?;
        let timeout=TimeVal::seconds(30);
        setsockopt(&socket,sockopt::ReceiveTimeout,&timeout)?;
        setsockopt(&socket,sockopt::SendTimeout,&timeout)?;
        connect(socket.as_raw_fd(),&UnixAddr::new("/run/neon-dsga/pg-stderr.sock")?)?;
        let peer=getsockopt(&socket,sockopt::PeerCredentials)?;
        ensure!(peer.uid()==0&&peer.pid()>1,"PG stderr Root peer differs");
        let request=[b'N',b'D',b'S',b'G',b'P',b'S',b'0',b'1',0,0,0,1,0,0,0,0];
        let endpoints=[self.reader.as_raw_fd(),self.writer.as_raw_fd()];
        let sent=sendmsg::<()>(socket.as_raw_fd(),&[IoSlice::new(&request)],&[ControlMessage::ScmRights(&endpoints)],MsgFlags::MSG_NOSIGNAL,None)?;
        ensure!(sent==request.len(),"PG stderr registration short send; no retry");
        // 不提供ancillary buffer：任何附带rights均由kernel丢弃并置CTRUNC，绝不收养。
        let mut bytes=[0u8;17];let mut iov=[IoSliceMut::new(&mut bytes)];
        let message=recvmsg::<()>(socket.as_raw_fd(),&mut iov,None,MsgFlags::empty())?;
        let size=message.bytes;let flags=message.flags;
        ensure!(size==16&&!flags.intersects(MsgFlags::MSG_TRUNC|MsgFlags::MSG_CTRUNC),"PG stderr registration invalid reply; no retry");
        ensure!(bytes[..8]==*b"NDSGPS1A"&&bytes[8..16]==[0,0,0,1,0,0,0,0],"PG stderr registration unconfirmed; no retry");
        // 保持owned对象直到configure，传出的SCM副本不会改变原Rust所有权。
        let _=socket.as_fd();
        Ok(())
    }

    /// Root必须先登记这两个原对象。Command配置持有write端，因此spawn后须立即drop
    /// 原Command；不能在等待PG/EOF时让它继续保活write端。
    pub(crate) fn configure(self, command: &mut Command) -> File {
        command.stderr(Stdio::from(File::from(self.writer)));
        self.reader
    }
}


/// 此读取只选择新管道协议；不签来源。缺文件/未知版本/坏JSON不得降回旧stdio。
#[cfg(target_os="linux")]
pub(crate) fn root_registration_required(managed: bool) -> Result<bool> {
    if !managed { return Ok(false); }
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file=std::fs::OpenOptions::new().read(true)
        .custom_flags(nix::libc::O_NOFOLLOW|nix::libc::O_CLOEXEC)
        .open("/neonvm/runtime/dsga-native-birth.json")?;
    let mut raw=Vec::new();file.take(16*1024+1).read_to_end(&mut raw)?;
    ensure!(raw.len()<=16*1024,"PG stderr policy exceeds fixed bound");
    parse_protocol_selection(&raw)

}

fn parse_protocol_selection(raw: &[u8]) -> Result<bool> {
    ensure!(raw.iter().find(|b| !b.is_ascii_whitespace())==Some(&b'{'),"PG stderr policy must be an object");
    #[derive(serde::Deserialize)]
    struct Selection {
        #[serde(default)]
        array_helper_protocol_version: u32,
    }
    let policy: Selection=serde_json::from_slice(raw)?;
    match policy.array_helper_protocol_version {
        0 => Ok(false),
        // The HugeTLB array helper uses v2. Root still registers the
        // original PG stderr pipe over the same registration protocol.
        1 | 2 => Ok(true),
        _ => anyhow::bail!("unsupported PG stderr protocol selection"),
    }
}

#[derive(Debug)]
pub(crate) struct DrainReceipt {
    pub(crate) received_bytes: u64,
    pub(crate) emitted_groups: u64,
    pub(crate) max_line_bytes: usize,
    pub(crate) max_group_bytes: usize,
    pub(crate) eof_observed: bool,
}

// 16 KiB 单行和 64 KiB 分组只计日志正文。复用同一分组缓冲区存放首尾标记，
// 每次输出完整一组，不在等待管道或扫描字节期间占用 stderr 锁。
const PG_PREFIX: &[u8] = b"PG:";

pub(crate) struct BoundedLogs {
    line: Vec<u8>,
    group: Vec<u8>,
    timestamp: Regex,
    fragmented: bool,
    has_group: bool,
    strict: bool,
    first_error: Option<io::Error>,
    receipt: DrainReceipt,
}

impl BoundedLogs {
    pub(crate) fn new() -> Self {
        Self {
            line: Vec::with_capacity(LINE_BYTES), group: Vec::with_capacity(GROUP_BYTES + PG_PREFIX.len() + 1),
            timestamp: Regex::new(r"^\d+-\d{2}-\d{2} \d{2}:\d{2}:\d{2}").expect("fixed timestamp regex"),
            fragmented: false, has_group: false,
            strict: false,
            first_error: None,
            receipt: DrainReceipt { received_bytes: 0, emitted_groups: 0, max_line_bytes: 0, max_group_bytes: 0, eof_observed: false },
        }
    }

    /// 普通 stderr 仍要求有效 UTF-8。Root 原始管道保留既有替换策略。
    pub(crate) fn strict_utf8() -> Self {
        Self { strict: true, ..Self::new() }
    }

    /// 输出错误延后到 finish 报告。即使目标写入失败，也必须继续排空原管道。
    pub(crate) fn flush(&mut self, output: &mut impl Write) -> io::Result<()> {
        if self.has_group {
            self.group.push(b'\n');
            let result = output.write_all(&self.group);
            self.group.clear();
            self.has_group = false;
            match result {
                Ok(()) => {
                    self.receipt.emitted_groups = self.receipt.emitted_groups.checked_add(1)
                        .ok_or_else(|| io::Error::other("PG log counter overflow"))?;
                }
                Err(error) => {
                    self.first_error.get_or_insert(error);
                }
            }
        }
        Ok(())
    }

    fn append_line(&mut self, output: &mut impl Write, fragment: bool) -> io::Result<()> {
        let line = if self.strict {
            match std::str::from_utf8(&self.line) {
                Ok(valid) => valid.to_owned(),
                Err(_) => {
                    self.first_error.get_or_insert_with(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in PG stderr")
                    });
                    self.line.clear();
                    return self.flush(output);
                }
            }
        } else {
            String::from_utf8_lossy(&self.line).into_owned()
        };
        if self.timestamp.is_match(&line) || self.group.len() + line.len() + 3 > PG_PREFIX.len() + GROUP_BYTES {
            self.flush(output)?;
        }
        if self.has_group {
            self.group.extend_from_slice("\u{200B}".as_bytes());
        } else {
            self.group.extend_from_slice(PG_PREFIX);
        }
        self.group.extend_from_slice(line.as_bytes());
        self.has_group = true;
        self.receipt.max_group_bytes = self.receipt.max_group_bytes.max(self.group.len() - PG_PREFIX.len());
        self.line.clear();
        if fragment { self.flush(output)?; }
        Ok(())
    }

    pub(crate) fn feed(&mut self, bytes: &[u8], output: &mut impl Write) -> io::Result<()> {
        self.receipt.received_bytes = self.receipt.received_bytes.checked_add(bytes.len() as u64).ok_or_else(|| io::Error::other("PG log byte overflow"))?;
        for &byte in bytes {
            if byte == b'\n' {
                if self.line.last() == Some(&b'\r') { self.line.pop(); }
                if !self.line.is_empty() || !self.fragmented { self.append_line(output, false)?; }
                self.fragmented = false;
                continue;
            }
            self.line.push(byte);
            self.receipt.max_line_bytes = self.receipt.max_line_bytes.max(self.line.len());
            if self.line.len() == LINE_BYTES {
                // 保留跨fragment边界的最多3个UTF8未完成字节，不把正常字符截成替换符。
                // 普通模式还需保留末尾 CR，下一字节若为 LF 再去掉它。
                let keep = match std::str::from_utf8(&self.line) {
                    Ok(_) if self.strict && byte == b'\r' => 1,
                    Err(e) if e.error_len().is_none() => self.line.len() - e.valid_up_to(),
                    _ => 0,
                };
                let tail = self.line[self.line.len()-keep..].to_vec();
                self.line.truncate(self.line.len()-keep);
                self.append_line(output, true)?;
                self.line.extend_from_slice(&tail);
                self.fragmented = true;
            }
        }
        Ok(())
    }

    /// 只有调用者实际读到 EOF 后才能调用。已有输出错误时不得返回成功回执。
    pub(crate) fn finish(mut self, output: &mut impl Write) -> io::Result<DrainReceipt> {
        if !self.line.is_empty() { self.append_line(output, false)?; }
        self.flush(output)?;
        if let Some(error) = self.first_error {
            return Err(error);
        }
        self.receipt.eof_observed = true;
        Ok(self.receipt)
    }
}

/// 只有真实read返回0才产生EOF receipt；错误/取消/输出失败不补成功。
/// 100ms只刷新已完成的组，不创建无界line/String/Vec<String>队列。
pub(crate) fn drain_original_pg_stderr(
    input: File,
    stop: tokio_util::sync::CancellationToken,
) -> Result<DrainReceipt> {
    drain_to(input, stop, &mut io::stderr())
}

fn drain_to(
    mut input: File,
    stop: tokio_util::sync::CancellationToken,
    output: &mut impl Write,
) -> Result<DrainReceipt> {
    use std::io::Read;
    use std::os::fd::AsFd;

    use nix::poll::{PollFd, PollFlags, poll};

    // Root 仅持有原端点，唯一读者仍是此任务。不能改共享的文件状态标志。
    // 在可取消的短轮询后读取，避免在 Root 保留写端时遗留永久阻塞的后台读。
    let mut logs = BoundedLogs::new();
    let mut bytes = [0u8; READ_BYTES];
    loop {
        ensure!(!stop.is_cancelled(), "original PG stderr cancelled before EOF");
        let mut fds = [PollFd::new(input.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, 100u16) {
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(0) => {
                logs.flush(output)?;
                continue;
            }
            result => {
                result.context("original PG stderr poll")?;
                let events = fds[0].revents().context("unknown PG stderr poll event")?;
                ensure!(
                    events.intersects(PollFlags::POLLIN | PollFlags::POLLHUP)
                        && !events.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL),
                    "invalid PG stderr poll event"
                );
            }
        }
        match input.read(&mut bytes) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("original PG stderr read"),
            Ok(0) => {
                let receipt = logs.finish(output).context("original PG stderr EOF")?;
                ensure!(!stop.is_cancelled(), "original PG stderr cancelled at EOF");
                return Ok(receipt);
            }
            Ok(n) => logs.feed(&bytes[..n], output)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_protocol_selection_rejects_malformed_or_duplicate() -> Result<()> {
        assert!(!parse_protocol_selection(br#"{}"#)?);
        assert!(!parse_protocol_selection(br#"{"array_helper_protocol_version":0}"#)?);
        assert!(parse_protocol_selection(br#"{"array_helper_protocol_version":1}"#)?);
        assert!(parse_protocol_selection(br#"{"protocol_version":2,"array_helper_protocol_version":2}"#)?);
        for raw in [br#"{"array_helper_protocol_version":3}"#.as_slice(), br#"{"array_helper_protocol_version":null}"#, br#"{"array_helper_protocol_version":1,"array_helper_protocol_version":0}"#, br#"[]"#, br#"{"array_helper_protocol_version":"1"}"#] {
            assert!(parse_protocol_selection(raw).is_err());
        }
        Ok(())
    }

    #[test]
    fn unit_bounded_single_line_and_group() -> Result<()> {
        let mut logs = BoundedLogs::new();
        let mut output = Vec::new();
        for _ in 0..1024 { logs.feed(&[b'x'; 8192], &mut output)?; }
        logs.feed(b"\n", &mut output)?;
        for _ in 0..65536 { logs.feed(b"continuation\n", &mut output)?; }
        let result = logs.finish(&mut output)?;
        assert!(result.eof_observed);
        assert!(result.max_line_bytes <= LINE_BYTES);
        assert!(result.max_group_bytes <= GROUP_BYTES);
        assert_eq!(output.iter().filter(|&&x| x == b'x').count(), 8<<20);
        Ok(())
    }

    #[test]
    fn unit_ordinary_multiline_format_and_crlf() -> Result<()> {
        let mut logs = BoundedLogs::new();let mut output=Vec::new();
        logs.feed(b"2026-11-01 12:00:00 LOG: first\r\nDETAIL: detail\n2026-11-01 12:00:01 LOG: second\n", &mut output)?;
        logs.finish(&mut output)?;
        assert_eq!(String::from_utf8(output)?, "PG:2026-11-01 12:00:00 LOG: first\u{200B}DETAIL: detail\nPG:2026-11-01 12:00:01 LOG: second\n");
        Ok(())
    }

    #[test]
    fn unit_empty_lines_are_preserved() -> Result<()> {
        let mut logs=BoundedLogs::new();let mut output=Vec::new();
        logs.feed(b"\n\nline\n",&mut output)?;logs.finish(&mut output)?;
        assert_eq!(String::from_utf8(output)?,"PG:\u{200B}\u{200B}line\n");Ok(())
    }

    #[test]
    fn unit_utf8_fragment_boundary_and_output_failure() -> Result<()> {
        let mut logs=BoundedLogs::new();let mut output=Vec::new();
        let text="€".repeat(20000);
        for chunk in text.as_bytes().chunks(7) { logs.feed(chunk,&mut output)?; }
        logs.finish(&mut output)?;
        assert!(!String::from_utf8(output)?.contains('�'));
        struct Broken;
        impl Write for Broken { fn write(&mut self,_:&[u8])->io::Result<usize>{Err(io::Error::other("TEST_ONLY sink failure"))} fn flush(&mut self)->io::Result<()>{Ok(())} }
        let mut logs=BoundedLogs::new();logs.feed(b"unfinished",&mut Vec::new())?;
        assert!(logs.finish(&mut Broken).is_err());
        Ok(())
    }

// 在真实 stderr 之外注入写错。后续成功或另一种错误都不能覆盖首个失败。
    struct FailingSink {
        attempts: usize,
        persistent: bool,
        later: Vec<u8>,
    }

    impl FailingSink {
        fn new(persistent: bool) -> Self {
            Self {
                attempts: 0,
                persistent,
                later: Vec::new(),
            }
        }
    }

    impl Write for FailingSink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.attempts += 1;
            if self.attempts == 1 {
                return Err(io::Error::other("first output failure"));
            }
            if self.persistent {
                return Err(io::Error::other("later output failure"));
            }
            self.later.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn unit_first_output_error_keeps_later_groups() -> Result<()> {
        let mut sink = FailingSink::new(false);
        let mut logs = BoundedLogs::new();
        logs.feed(b"one\n", &mut sink)?;
        logs.flush(&mut sink)?;
        assert_eq!(logs.receipt.emitted_groups, 0);
        logs.feed(b"two\n", &mut sink)?;
        logs.flush(&mut sink)?;
        assert_eq!(logs.receipt.emitted_groups, 1);
        logs.feed(b"last", &mut sink)?;
        let failure = logs.finish(&mut sink).unwrap_err();
        assert_eq!(failure.to_string(), "first output failure");
        assert_eq!(sink.attempts, 3);
        assert_eq!(sink.later, b"PG:two\nPG:last\n");
        Ok(())
    }

    #[test]
    fn unit_repeated_output_errors_preserve_bounds() -> Result<()> {
        let mut sink = FailingSink::new(true);
        let mut logs = BoundedLogs::new();
        for _ in 0..128 {
            logs.feed(&[b'x'; READ_BYTES], &mut sink)?;
        }
        logs.feed(b"\n", &mut sink)?;
        for _ in 0..32768 {
            logs.feed(b"child\n", &mut sink)?;
        }
        assert_eq!(logs.receipt.received_bytes, (128 * READ_BYTES + 1 + 32768 * 6) as u64);
        assert_eq!(logs.receipt.emitted_groups, 0);
        assert_eq!(logs.receipt.max_line_bytes, LINE_BYTES);
        assert!(logs.receipt.max_group_bytes <= GROUP_BYTES);
        assert_eq!(logs.finish(&mut sink).unwrap_err().to_string(), "first output failure");
        assert!(sink.attempts > 128 * READ_BYTES / LINE_BYTES);
        assert!(sink.later.is_empty());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn original_pipe_failed_sink_drains_past_capacity() -> Result<()> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        use std::sync::mpsc::channel;
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        let (reader, writer) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
        let capacity = fcntl(&reader, FcntlArg::F_GETPIPE_SZ)? as usize;
        let flags = fcntl(&reader, FcntlArg::F_GETFL)?;
        let input = File::from(reader);
        let retained = input.try_clone()?;
        let groups = capacity / LINE_BYTES + 4;
        // 模拟 Root 保留同一读端，但绝不代读。看门线程只在超时时解除测试阻塞。
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let (done, completion) = channel();
        let guard = std::thread::spawn(move || {
            let finished = completion.recv_timeout(Duration::from_secs(5));
            if finished.is_err() {
                cancel.cancel();
            }
            (finished, fcntl(&retained, FcntlArg::F_GETFL))
        });
        let producer = std::thread::spawn(move || -> io::Result<()> {
            let mut output = File::from(writer);
            for _ in 0..groups {
                output.write_all(&[b'q'; LINE_BYTES])?;
            }
            Ok(())
        });
        let mut sink = FailingSink::new(true);
        let result = drain_to(input, stop, &mut sink);
        let _ = done.send(());
        let (finished, final_flags) = guard.join().unwrap();
        let written = producer.join().unwrap();
        finished.context("original pipe did not drain")?;
        written?;
        assert_eq!(final_flags?, flags);
        assert_eq!(sink.attempts, groups);
        let error = result.unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().to_string(), "first output failure");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn original_pipe_cancellation_cannot_confirm_eof() -> Result<()> {
        use nix::fcntl::OFlag;
        use tokio_util::sync::CancellationToken;

        let (reader, held) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(drain_to(File::from(reader), stop, &mut io::sink()).is_err());
        drop(held);

        // EOF 触发尾组写出，此时才收到取消也不能回报成功。
        struct CancelOnTail(CancellationToken);
        impl Write for CancelOnTail {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.cancel();
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (reader, writer) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
        File::from(writer).write_all(b"last line without newline")?;
        let stop = CancellationToken::new();
        let mut sink = CancelOnTail(stop.clone());
        let result = drain_to(File::from(reader), stop.clone(), &mut sink);
        assert!(stop.is_cancelled());
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        Ok(())
    }
}
