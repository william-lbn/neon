#![allow(clippy::todo)]

use std::ffi::CString;
use std::str::FromStr;

use postgres_ffi::WAL_SEGMENT_SIZE;
use utils::id::TenantTimelineId;
use utils::lsn::Lsn;

use crate::api_bindings::{Level, create_api, take_vec_u8};
use crate::bindings::{
    NeonWALReadResult, Safekeeper, WalProposer, WalProposerBroadcast, WalProposerConfig,
    WalProposerCreate, WalProposerFree, WalProposerPoll, WalProposerStart,
};

/// Rust high-level wrapper for C walproposer API. Many methods are not required
/// for simple cases, hence todo!() in default implementations.
///
/// Refer to `pgxn/neon/walproposer.h` for documentation.
pub trait ApiImpl {
    fn get_shmem_state(&self) -> *mut crate::bindings::WalproposerShmemState {
        todo!()
    }

    fn start_streaming(&self, _startpos: u64, _callback: &StreamingCallback) {
        todo!()
    }

    fn get_flush_rec_ptr(&self) -> u64 {
        todo!()
    }

    fn update_donor(&self, _donor: &mut Safekeeper, _donor_lsn: u64) {
        todo!()
    }

    fn get_current_timestamp(&self) -> i64 {
        todo!()
    }

    fn conn_error_message(&self, _sk: &mut Safekeeper) -> String {
        todo!()
    }

    fn conn_status(&self, _sk: &mut Safekeeper) -> crate::bindings::WalProposerConnStatusType {
        todo!()
    }

    fn conn_connect_start(&self, _sk: &mut Safekeeper) {
        todo!()
    }

    fn conn_connect_poll(
        &self,
        _sk: &mut Safekeeper,
    ) -> crate::bindings::WalProposerConnectPollStatusType {
        todo!()
    }

    fn conn_send_query(&self, _sk: &mut Safekeeper, _query: &str) -> bool {
        todo!()
    }

    fn conn_get_query_result(
        &self,
        _sk: &mut Safekeeper,
    ) -> crate::bindings::WalProposerExecStatusType {
        todo!()
    }

    fn conn_flush(&self, _sk: &mut Safekeeper) -> i32 {
        todo!()
    }

    fn conn_finish(&self, _sk: &mut Safekeeper) {
        todo!()
    }

    fn conn_async_read(
        &self,
        _sk: &mut Safekeeper,
        _vec: &mut Vec<u8>,
    ) -> crate::bindings::PGAsyncReadResult {
        todo!()
    }

    fn conn_async_write(
        &self,
        _sk: &mut Safekeeper,
        _buf: &[u8],
    ) -> crate::bindings::PGAsyncWriteResult {
        todo!()
    }

    fn conn_blocking_write(&self, _sk: &mut Safekeeper, _buf: &[u8]) -> bool {
        todo!()
    }

    fn recovery_download(&self, _wp: &mut WalProposer, _sk: &mut Safekeeper) -> bool {
        todo!()
    }

    fn wal_reader_allocate(&self, _sk: &mut Safekeeper) -> NeonWALReadResult {
        todo!()
    }

    fn wal_read(&self, _sk: &mut Safekeeper, _buf: &mut [u8], _startpos: u64) -> NeonWALReadResult {
        todo!()
    }

    fn wal_reader_events(&self, _sk: &mut Safekeeper) -> u32 {
        todo!()
    }

    fn init_event_set(&self, _wp: &mut WalProposer) {
        todo!()
    }

    fn update_event_set(&self, _sk: &mut Safekeeper, _events_mask: u32) {
        todo!()
    }

    fn active_state_update_event_set(&self, _sk: &mut Safekeeper) {
        todo!()
    }

    fn add_safekeeper_event_set(&self, _sk: &mut Safekeeper, _events_mask: u32) {
        todo!()
    }

    fn rm_safekeeper_event_set(&self, _sk: &mut Safekeeper) {
        todo!()
    }

    fn wait_event_set(&self, _wp: &mut WalProposer, _timeout_millis: i64) -> WaitResult {
        todo!()
    }

    fn strong_random(&self, _buf: &mut [u8]) -> bool {
        todo!()
    }

    fn get_redo_start_lsn(&self) -> u64 {
        todo!()
    }

    fn finish_sync_safekeepers(&self, _lsn: u64) -> ! {
        todo!()
    }

    fn process_safekeeper_feedback(&mut self, _wp: &mut WalProposer, _sk: &mut Safekeeper) {
        todo!()
    }

    fn log_internal(&self, _wp: &mut WalProposer, _level: Level, _msg: &str) {
        todo!()
    }

    fn after_election(&self, _wp: &mut WalProposer) {
        todo!()
    }

    /* BEGIN_HADRON */
    fn reset_safekeeper_statuses_for_metrics(&self, _wp: &mut WalProposer, _num_safekeepers: u32) {
        // Do nothing for testing purposes.
    }

    fn update_safekeeper_status_for_metrics(
        &self,
        _wp: &mut WalProposer,
        _sk_index: u32,
        _status: u8,
    ) {
        // Do nothing for testing purposes.
    }
    /* END_HADRON */
}

#[derive(Debug)]
pub enum WaitResult {
    Latch,
    Timeout,
    Network(*mut Safekeeper, u32),
}

#[derive(Clone)]
pub struct Config {
    /// Tenant and timeline id
    pub ttid: TenantTimelineId,
    /// List of safekeepers in format `host:port`
    pub safekeepers_list: Vec<String>,
    /// libpq connection info options
    pub safekeeper_conninfo_options: String,
    /// Safekeeper reconnect timeout in milliseconds
    pub safekeeper_reconnect_timeout: i32,
    /// Safekeeper connection timeout in milliseconds
    pub safekeeper_connection_timeout: i32,
    /// walproposer mode, finish when all safekeepers are synced or subscribe
    /// to WAL streaming
    pub sync_safekeepers: bool,
}

/// WalProposer main struct. C methods are reexported as Rust functions.
pub struct Wrapper {
    wp: *mut WalProposer,
    _safekeepers_list_vec: Vec<u8>,
}

impl Wrapper {
    pub fn new(api: Box<dyn ApiImpl>, config: Config) -> Wrapper {
        let neon_tenant = CString::new(config.ttid.tenant_id.to_string())
            .unwrap()
            .into_raw();
        let neon_timeline = CString::new(config.ttid.timeline_id.to_string())
            .unwrap()
            .into_raw();

        let mut safekeepers_list_vec = CString::new(config.safekeepers_list.join(","))
            .unwrap()
            .into_bytes_with_nul();
        assert!(safekeepers_list_vec.len() == safekeepers_list_vec.capacity());
        let safekeepers_list = safekeepers_list_vec.as_mut_ptr() as *mut std::ffi::c_char;
        let safekeeper_conninfo_options = CString::from_str(&config.safekeeper_conninfo_options)
            .unwrap()
            .into_raw();

        let callback_data = Box::into_raw(Box::new(api)) as *mut ::std::os::raw::c_void;

        let c_config = WalProposerConfig {
            neon_tenant,
            neon_timeline,
            safekeepers_list,
            safekeeper_conninfo_options,
            safekeeper_reconnect_timeout: config.safekeeper_reconnect_timeout,
            safekeeper_connection_timeout: config.safekeeper_connection_timeout,
            wal_segment_size: WAL_SEGMENT_SIZE as i32, // default 16MB
            syncSafekeepers: config.sync_safekeepers,
            systemId: 0,
            pgTimeline: 1,
            proto_version: 3,
            callback_data,
        };
        let c_config = Box::into_raw(Box::new(c_config));

        let api = create_api();
        let wp = unsafe { WalProposerCreate(c_config, api) };
        Wrapper {
            wp,
            _safekeepers_list_vec: safekeepers_list_vec,
        }
    }

    pub fn start(&self) {
        unsafe { WalProposerStart(self.wp) }
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        unsafe {
            let config = (*self.wp).config;
            drop(Box::from_raw(
                (*config).callback_data as *mut Box<dyn ApiImpl>,
            ));
            drop(CString::from_raw((*config).neon_tenant));
            drop(CString::from_raw((*config).neon_timeline));
            drop(Box::from_raw(config));

            for i in 0..(*self.wp).n_safekeepers {
                let sk = &mut (*self.wp).safekeeper[i as usize];
                take_vec_u8(&mut sk.inbuf);
            }

            WalProposerFree(self.wp);
        }
    }
}

pub struct StreamingCallback {
    wp: *mut WalProposer,
}

impl StreamingCallback {
    pub fn new(wp: *mut WalProposer) -> StreamingCallback {
        StreamingCallback { wp }
    }

    pub fn broadcast(&self, startpos: Lsn, endpos: Lsn) {
        unsafe { WalProposerBroadcast(self.wp, startpos.0, endpos.0) }
    }

    pub fn poll(&self) {
        unsafe { WalProposerPoll(self.wp) }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, UnsafeCell};
    use std::ffi::CString;
    use std::panic::{catch_unwind, resume_unwind};

    use utils::id::TenantTimelineId;

    use super::ApiImpl;
    use crate::api_bindings::Level;
    use crate::bindings::{self, NeonWALReadResult, PG_VERSION_NUM, Safekeeper, WalProposer};
    use crate::walproposer::Wrapper;

    #[derive(Clone, Copy)]
    struct WaitEventsData {
        sk: *mut Safekeeper,
        event_mask: u32,
    }

    // Script the peer, not the state machine. The real C proposer drives every step.
    enum Step {
        Blocking(Vec<u8>),
        Async(Vec<u8>),
        Read(Vec<u8>),
        WouldBlock,
        Active,
        Feedback(u64),
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Stop {
        Finished(u64),
        Waiting,
        VoteMismatch,
        StaleAck,
        GenerationMismatch,
        Unexpected,
    }

    struct MockImpl {
        wait_events: Cell<WaitEventsData>,
        script: Vec<Step>,
        cursor: Cell<usize>,
        mismatch: Cell<Option<usize>>,
        polls: Cell<usize>,
        shmem: UnsafeCell<bindings::WalproposerShmemState>,
    }

    impl MockImpl {
        // Plain extern "C" callbacks cannot unwind. Record the first bad step and
        // check it on the Rust side, including if C returns a plausible LSN early.
        fn next(&self) -> Option<&Step> {
            let pos = self.cursor.get();
            self.cursor.set(pos.saturating_add(1));
            self.script.get(pos)
        }

        fn check(&self, matches: bool) {
            if !matches && self.mismatch.get().is_none() {
                self.mismatch.set(Some(self.cursor.get()));
            }
        }

        // Only the C-unwind callbacks named in build.rs may end the mock run.
        fn stop(&self, reason: Stop) -> ! {
            resume_unwind(Box::new((reason, self.cursor.get(), self.mismatch.get())))
        }
    }

    impl ApiImpl for MockImpl {
        fn get_shmem_state(&self) -> *mut bindings::WalproposerShmemState {
            self.shmem.get()
        }

        fn get_current_timestamp(&self) -> i64 {
            0
        }

        fn update_donor(&self, _: &mut Safekeeper, donor_lsn: u64) {
            self.check(donor_lsn == TARGET);
        }

        fn start_streaming(&self, _: u64, _: &super::StreamingCallback) {
            self.stop(Stop::Unexpected);
        }

        fn get_flush_rec_ptr(&self) -> u64 {
            self.check(false);
            0
        }

        fn get_redo_start_lsn(&self) -> u64 {
            self.check(false);
            0
        }

        fn conn_error_message(&self, _: &mut Safekeeper) -> String {
            self.check(false);
            String::new()
        }

        fn conn_flush(&self, _: &mut Safekeeper) -> i32 {
            self.check(false);
            0
        }

        fn conn_finish(&self, _: &mut Safekeeper) {
            self.check(false);
        }

        fn conn_status(&self, _: &mut Safekeeper) -> bindings::WalProposerConnStatusType {
            bindings::WalProposerConnStatusType_WP_CONNECTION_OK
        }

        fn conn_connect_start(&self, _: &mut Safekeeper) {}

        fn conn_connect_poll(
            &self,
            _: &mut Safekeeper,
        ) -> bindings::WalProposerConnectPollStatusType {
            bindings::WalProposerConnectPollStatusType_WP_CONN_POLLING_OK
        }

        fn conn_send_query(&self, _: &mut Safekeeper, _: &str) -> bool {
            true
        }

        fn conn_get_query_result(&self, _: &mut Safekeeper) -> bindings::WalProposerExecStatusType {
            bindings::WalProposerExecStatusType_WP_EXEC_SUCCESS_COPYBOTH
        }

        fn conn_async_read(
            &self,
            _: &mut Safekeeper,
            vec: &mut Vec<u8>,
        ) -> bindings::PGAsyncReadResult {
            match self.next() {
                Some(Step::Read(reply)) => {
                    vec.extend_from_slice(reply);
                    bindings::PGAsyncReadResult_PG_ASYNC_READ_SUCCESS
                }
                Some(Step::WouldBlock) => bindings::PGAsyncReadResult_PG_ASYNC_READ_TRY_AGAIN,
                _ => {
                    self.check(false);
                    bindings::PGAsyncReadResult_PG_ASYNC_READ_TRY_AGAIN
                }
            }
        }

        fn conn_blocking_write(&self, _: &mut Safekeeper, buf: &[u8]) -> bool {
            self.check(
                matches!(self.next(), Some(Step::Blocking(frame)) if frame.as_slice() == buf),
            );
            true
        }

        fn conn_async_write(&self, _: &mut Safekeeper, buf: &[u8]) -> bindings::PGAsyncWriteResult {
            self.check(matches!(self.next(), Some(Step::Async(frame)) if frame.as_slice() == buf));
            bindings::PGAsyncWriteResult_PG_ASYNC_WRITE_SUCCESS
        }

        fn recovery_download(&self, _: &mut WalProposer, _: &mut Safekeeper) -> bool {
            true
        }

        fn wal_reader_allocate(&self, _: &mut Safekeeper) -> NeonWALReadResult {
            bindings::NeonWALReadResult_NEON_WALREAD_SUCCESS
        }

        fn wal_reader_events(&self, _: &mut Safekeeper) -> u32 {
            0
        }

        fn wal_read(&self, _: &mut Safekeeper, _: &mut [u8], _: u64) -> NeonWALReadResult {
            // At the elected boundary all append requests must be empty.
            self.check(false);
            bindings::NeonWALReadResult_NEON_WALREAD_WOULDBLOCK
        }

        fn init_event_set(&self, _: &mut WalProposer) {}

        fn update_event_set(&self, sk: &mut Safekeeper, event_mask: u32) {
            self.wait_events.set(WaitEventsData { sk, event_mask });
        }

        fn active_state_update_event_set(&self, sk: &mut Safekeeper) {
            self.check(matches!(self.next(), Some(Step::Active)));
            self.update_event_set(sk, bindings::WL_SOCKET_READABLE);
        }

        fn process_safekeeper_feedback(&mut self, _: &mut WalProposer, sk: &mut Safekeeper) {
            let reply = &sk.appendResponse;
            self.check(matches!(self.next(), Some(Step::Feedback(commit))
                if reply.generation == 0 && reply.term == 3 &&
                   reply.flushLsn == TARGET && reply.commitLsn == *commit));
        }

        fn add_safekeeper_event_set(&self, sk: &mut Safekeeper, event_mask: u32) {
            self.update_event_set(sk, event_mask);
        }

        fn rm_safekeeper_event_set(&self, _: &mut Safekeeper) {
            self.wait_events.set(WaitEventsData {
                sk: std::ptr::null_mut(),
                event_mask: 0,
            });
        }

        fn wait_event_set(&self, _: &mut WalProposer, _: i64) -> super::WaitResult {
            let data = self.wait_events.get();
            let polls = self.polls.get();
            if polls >= 16
                || data.sk.is_null()
                || data.event_mask == 0
                || self.mismatch.get().is_some()
            {
                self.stop(Stop::Unexpected);
            }
            if self.cursor.get() == self.script.len() {
                self.stop(Stop::Waiting);
            }
            self.polls.set(polls + 1);
            super::WaitResult::Network(data.sk, data.event_mask)
        }

        fn strong_random(&self, buf: &mut [u8]) -> bool {
            buf.fill(0);
            true
        }

        fn finish_sync_safekeepers(&self, lsn: u64) -> ! {
            self.stop(Stop::Finished(lsn))
        }

        fn log_internal(&self, _: &mut WalProposer, level: Level, msg: &str) {
            match level {
                Level::Fatal if msg == "unexpected vote generation or term during sync" => {
                    self.stop(Stop::VoteMismatch)
                }
                Level::Fatal if msg == "stale append response term during sync" => {
                    self.stop(Stop::StaleAck)
                }
                Level::Fatal if msg.ends_with("sent response with generation 1, expected 0") => {
                    self.stop(Stop::GenerationMismatch)
                }
                Level::Fatal | Level::Error | Level::Panic => self.stop(Stop::Unexpected),
                _ => {}
            }
        }

        fn after_election(&self, _: &mut WalProposer) {}
    }

    const TARGET: u64 = 0x539;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Case {
        AtTarget,
        Behind,
        Empty,
        FlushOnly,
        OldVote,
        WrongVoteGeneration,
        OldAck,
        WrongGeneration,
    }

    // Protocol v3 uses network byte order. No WAL payload or pageserver feedback.
    fn append(commit: u64, truncate: u64) -> Vec<u8> {
        let mut msg = vec![b'a'];
        msg.extend(0_u32.to_be_bytes());
        for field in [3, TARGET, TARGET, commit, truncate] {
            msg.extend(field.to_be_bytes());
        }
        msg
    }

    fn feedback(generation: u32, term: u64, commit: u64) -> Vec<u8> {
        let mut msg = vec![b'a'];
        msg.extend(generation.to_be_bytes());
        for field in [term, TARGET, commit, 0, 0, 0] {
            msg.extend(field.to_be_bytes());
        }
        msg
    }

    fn run_sync(case: Case, expected: Stop) -> anyhow::Result<()> {
        let ttid = TenantTimelineId::new(
            "9e4c8f36063c6c6e93bc20d65a820f3d".parse()?,
            "9e4c8f36063c6c6e93bc20d65a820f3d".parse()?,
        );

        // Messages definitions are at walproposer.h
        // xxx: it would be better to extract them from safekeeper crate and
        // use serialization/deserialization here.
        let greeting_tag = (b'g').to_be_bytes();
        let tenant_id = CString::new(ttid.tenant_id.to_string())
            .unwrap()
            .into_bytes_with_nul();
        let timeline_id = CString::new(ttid.timeline_id.to_string())
            .unwrap()
            .into_bytes_with_nul();
        let mconf_gen = 0_u32.to_be_bytes();
        let mconf_members_len = 0_u32.to_be_bytes();
        let mconf_members_new_len = 0_u32.to_be_bytes();
        let pg_version: [u8; 4] = PG_VERSION_NUM.to_be_bytes();
        let system_id = 0_u64.to_be_bytes();
        let wal_seg_size = 16777216_u32.to_be_bytes();

        let proposer_greeting = [
            greeting_tag.as_slice(),
            tenant_id.as_slice(),
            timeline_id.as_slice(),
            mconf_gen.as_slice(),
            mconf_members_len.as_slice(),
            mconf_members_new_len.as_slice(),
            pg_version.as_slice(),
            system_id.as_slice(),
            wal_seg_size.as_slice(),
        ]
        .concat();

        let voting_tag = (b'v').to_be_bytes();
        let vote_request_term = 3_u64.to_be_bytes();
        let vote_request = [
            voting_tag.as_slice(),
            mconf_gen.as_slice(),
            vote_request_term.as_slice(),
        ]
        .concat();

        let acceptor_greeting_term = 2_u64.to_be_bytes();
        let acceptor_greeting_node_id = 1_u64.to_be_bytes();
        let acceptor_greeting = [
            greeting_tag.as_slice(),
            acceptor_greeting_node_id.as_slice(),
            mconf_gen.as_slice(),
            mconf_members_len.as_slice(),
            mconf_members_new_len.as_slice(),
            acceptor_greeting_term.as_slice(),
        ]
        .concat();

        let flush = if case == Case::Empty { 0 } else { TARGET };
        let truncate = if case == Case::Behind {
            TARGET - 1
        } else {
            flush
        };
        let mut vote = vec![b'v'];
        vote.extend(u32::from(case == Case::WrongVoteGeneration).to_be_bytes());
        vote.extend(if case == Case::OldVote { 2_u64 } else { 3_u64 }.to_be_bytes());
        vote.push(1); // vote granted
        vote.extend(flush.to_be_bytes());
        vote.extend(truncate.to_be_bytes());
        if case == Case::Empty {
            vote.extend(0_u32.to_be_bytes());
        } else {
            vote.extend(1_u32.to_be_bytes());
            vote.extend(2_u64.to_be_bytes());
            vote.extend(TARGET.to_be_bytes());
        }
        let mut script = vec![
            Step::Blocking(proposer_greeting),
            Step::Read(acceptor_greeting),
            Step::Blocking(vote_request),
            Step::Read(vote),
        ];
        if !matches!(
            case,
            Case::Empty | Case::OldVote | Case::WrongVoteGeneration
        ) {
            let mut elected = vec![b'e'];
            elected.extend(mconf_gen);
            elected.extend(vote_request_term);
            elected.extend(TARGET.to_be_bytes());
            elected.extend(2_u32.to_be_bytes());
            for term in [2_u64, 3] {
                elected.extend(term.to_be_bytes());
                elected.extend(TARGET.to_be_bytes());
            }
            script.extend([
                Step::Async(elected),
                // StartStreaming sends once, then HandleElectedProposer broadcasts.
                Step::Async(append(0, truncate)),
                Step::Active,
                Step::Async(append(0, truncate)),
                Step::Active,
                Step::Read(feedback(0, 3, 0)),
                // Quorum flush advances commit before feedback and truncate.
                Step::Async(append(TARGET, truncate)),
                Step::Active,
                Step::Feedback(0),
                Step::WouldBlock,
                Step::Active,
            ]);
            match case {
                Case::FlushOnly => {}
                Case::OldAck => script.push(Step::Read(feedback(0, 2, TARGET))),
                Case::WrongGeneration => script.push(Step::Read(feedback(1, 3, TARGET))),
                _ => script.extend([
                    Step::Read(feedback(0, 3, TARGET)),
                    Step::Feedback(TARGET),
                    // The final broadcast advertises the updated truncate LSN.
                    Step::Async(append(TARGET, TARGET)),
                    Step::Active,
                ]),
            }
        }
        let expected_steps = script.len();
        let my_impl: Box<dyn ApiImpl> = Box::new(MockImpl {
            wait_events: Cell::new(WaitEventsData {
                sk: std::ptr::null_mut(),
                event_mask: 0,
            }),
            script,
            cursor: Cell::new(0),
            mismatch: Cell::new(None),
            polls: Cell::new(0),
            shmem: UnsafeCell::new(crate::api_bindings::empty_shmem()),
        });
        let config = crate::walproposer::Config {
            ttid,
            safekeepers_list: vec!["localhost:5000".to_string()],
            safekeeper_conninfo_options: String::new(),
            safekeeper_reconnect_timeout: 1000,
            safekeeper_connection_timeout: 10000,
            sync_safekeepers: true,
        };

        let wp = Wrapper::new(my_impl, config);

        let stop = catch_unwind(|| wp.start()).expect_err("sync returned without a terminal event");
        let observed = stop
            .downcast::<(Stop, usize, Option<usize>)>()
            .unwrap_or_else(|unrelated| resume_unwind(unrelated));
        assert_eq!(*observed, (expected, expected_steps, None));
        Ok(())
    }

    #[test]
    fn test_simple_sync_safekeepers() -> anyhow::Result<()> {
        run_sync(Case::AtTarget, Stop::Finished(TARGET))
    }

    #[test]
    fn test_sync_when_truncate_is_behind() -> anyhow::Result<()> {
        run_sync(Case::Behind, Stop::Finished(TARGET))
    }

    #[test]
    fn test_sync_empty_bootstrap_stops_after_vote() -> anyhow::Result<()> {
        run_sync(Case::Empty, Stop::Finished(0))
    }

    #[test]
    fn test_sync_flush_without_commit_still_waits() -> anyhow::Result<()> {
        run_sync(Case::FlushOnly, Stop::Waiting)
    }

    #[test]
    fn test_sync_rejects_stale_vote() -> anyhow::Result<()> {
        run_sync(Case::OldVote, Stop::VoteMismatch)?;
        run_sync(Case::WrongVoteGeneration, Stop::VoteMismatch)
    }

    #[test]
    fn test_sync_rejects_stale_commit_ack() -> anyhow::Result<()> {
        run_sync(Case::OldAck, Stop::StaleAck)
    }

    #[test]
    fn test_sync_rejects_wrong_generation_ack() -> anyhow::Result<()> {
        run_sync(Case::WrongGeneration, Stop::GenerationMismatch)
    }
}
