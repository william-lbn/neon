//! 原预热任务在一个 Pageserver 进程和一个真实分片代次上的 I/O 归属。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::time::{sleep_until, Instant};
use tokio_util::sync::CancellationToken;
use utils::generation::Generation;
use utils::id::{TenantId, TimelineId};
use utils::shard::TenantShardId;
use uuid::Uuid;

use crate::context::pagestream_downloads::DownloadSummary;

pub(crate) const AUDIENCE: &str = "neon-pageserver-prewarm-v1";
const MAX_TASKS: usize = 4096;
const MAX_WORKERS: u16 = 256;
const MAX_LIFETIME: u64 = 3600;
const MAX_QPS: u32 = 1_000_000;
const RECEIPT_RETENTION: u64 = 24 * 3600;

pub(crate) static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub task_id: Uuid,
    pub operation_digest: String,
    pub compute_origin: Uuid,
    pub tenant_shard: TenantShardId,
    pub timeline_id: TimelineId,
    pub generation: u32,
    pub grant_sequence: u64,
}

impl Binding {
    fn valid(&self) -> bool {
        !self.task_id.is_nil()
            && !self.compute_origin.is_nil()
            && self.grant_sequence != 0
            && self.operation_digest.len() == 64
            && self
                .operation_digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub binding: Binding,
    pub provider_origin: Uuid,
    pub workers: u16,
    pub max_requests: u32,
    pub max_requests_per_second: u32,
    pub max_layer_bytes: u64,
    pub expires_at: u64,
}

impl Grant {
    pub(crate) fn task_id(&self) -> Uuid {
        let shard = self.binding.tenant_shard.to_string();
        let timeline = self.binding.timeline_id.to_string();
        let mut hash = Sha256::new();
        hash.update(b"neon-dsga-prewarm-task-v1\x00");
        hash.update(self.binding.operation_digest.as_bytes());
        hash.update(self.binding.compute_origin.as_bytes());
        hash.update(self.provider_origin.as_bytes());
        hash.update([shard.len() as u8]);
        hash.update(shard.as_bytes());
        hash.update(timeline.as_bytes());
        hash.update(self.binding.generation.to_be_bytes());
        hash.update(self.binding.grant_sequence.to_be_bytes());
        hash.update(self.workers.to_be_bytes());
        hash.update(self.max_requests.to_be_bytes());
        hash.update(self.max_requests_per_second.to_be_bytes());
        hash.update(self.max_layer_bytes.to_be_bytes());
        hash.update(self.expires_at.to_be_bytes());
        let mut id = [0u8; 16];
        id.copy_from_slice(&hash.finalize()[..16]);
        id[6] = (id[6] & 0x0f) | 0x80;
        id[8] = (id[8] & 0x3f) | 0x80;
        Uuid::from_bytes(id)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Locator {
    pub binding: Binding,
    pub provider_origin: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerClaims {
    pub binding: Binding,
    pub provider_origin: Uuid,
    pub worker: u16,
    pub exp: u64,
    pub aud: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Open,
    Cancelling,
    Completed,
    Cancelled,
    Unconfirmed,
}

#[derive(Debug, Serialize)]
pub(crate) struct Receipt {
    protocol_version: u8,
    scope: &'static str,
    pub binding: Binding,
    pub provider_origin: Uuid,
    phase: Phase,
    workers_open: u16,
    workers_completed: u16,
    requests_admitted: u32,
    layer_downloads_started: u64,
    layer_downloads_initialized: u64,
    layer_bytes_reserved: u64,
    host_release_authorized: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum Error {
    #[error("invalid original prewarm grant")]
    Invalid,
    #[error("original Pageserver process unavailable")]
    Origin,
    #[error("original prewarm task unavailable")]
    Unknown,
    #[error("original prewarm identity differs")]
    Conflict,
    #[error("Pageserver prewarm registration limit reached")]
    Full,
    #[error("original prewarm worker already connected or completed")]
    WorkerBusy,
    #[error("original prewarm task is closed or unresolved")]
    Closed,
    #[error("original prewarm request allowance exhausted")]
    Exhausted,
}

pub(crate) struct Registry {
    origin: Uuid,
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    tasks: HashMap<Uuid, Arc<Task>>,
    expiry_clock_floor: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Registry {
    pub(crate) fn new() -> Self {
        Self {
            origin: Uuid::new_v4(),
            state: Mutex::default(),
        }
    }

    pub(crate) fn origin(&self) -> Uuid {
        self.origin
    }

    pub(crate) fn register(&self, grant: Grant) -> Result<Receipt, Error> {
        self.register_at(grant, unix_now())
    }

    fn register_at(&self, grant: Grant, now_unix: u64) -> Result<Receipt, Error> {
        self.check_origin(grant.provider_origin)?;
        let mut state = self.state.lock().unwrap();
        // A clock rollback cannot reopen the validity window once this process
        // has expired and collected the original receipt.
        state.expiry_clock_floor = state.expiry_clock_floor.max(now_unix);
        let now_unix = state.expiry_clock_floor;
        if let Some(task) = state.tasks.get(&grant.binding.task_id) {
            if task.grant != grant {
                return Err(Error::Conflict);
            }
            return Ok(task.receipt());
        }
        let lifetime = grant.expires_at.saturating_sub(now_unix);
        if !grant.binding.valid()
            || grant.binding.task_id != grant.task_id()
            || grant.workers == 0
            || grant.workers > MAX_WORKERS
            || grant.max_requests == 0
            || !(1..=MAX_QPS).contains(&grant.max_requests_per_second)
            || !(1..=MAX_LIFETIME).contains(&lifetime)
        {
            return Err(Error::Invalid);
        }
        // The original sequence is part of one task's immutable binding. Two
        // independent Owners can register in either order on the same node.
        state.tasks.retain(|_, task| {
            task.grant.expires_at.saturating_add(RECEIPT_RETENTION) >= now_unix
                || !matches!(task.receipt().phase, Phase::Completed | Phase::Cancelled)
        });
        if state.tasks.len() == MAX_TASKS {
            return Err(Error::Full);
        }
        let now = Instant::now();
        let workers = vec![Worker::default(); usize::from(grant.workers)];
        let task = Arc::new(Task {
            grant,
            deadline: now + Duration::from_secs(lifetime),
            stop: CancellationToken::new(),
            state: Mutex::new(TaskState {
                workers,
                cancelled: false,
                sealed: false,
                unconfirmed: false,
                requests: 0,
                started: 0,
                initialized: 0,
                layer_bytes: 0,
                next_request: now,
            }),
        });
        let receipt = task.receipt();
        state.tasks.insert(task.grant.binding.task_id, task);
        Ok(receipt)
    }

    fn check_origin(&self, origin: Uuid) -> Result<(), Error> {
        if origin != self.origin {
            return Err(Error::Origin);
        }
        Ok(())
    }

    fn get(&self, binding: &Binding, origin: Uuid) -> Result<Arc<Task>, Error> {
        self.check_origin(origin)?;
        let state = self.state.lock().unwrap();
        let task = state.tasks.get(&binding.task_id).ok_or(Error::Unknown)?;
        if &task.grant.binding != binding {
            return Err(Error::Conflict);
        }
        Ok(task.clone())
    }

    pub(crate) fn observe(&self, key: &Locator) -> Result<Receipt, Error> {
        Ok(self.get(&key.binding, key.provider_origin)?.receipt())
    }

    pub(crate) fn cancel(&self, key: &Locator) -> Result<Receipt, Error> {
        let task = self.get(&key.binding, key.provider_origin)?;
        let mut state = task.state.lock().unwrap();
        if state.phase() != Phase::Completed {
            state.cancelled = true;
            task.stop.cancel();
        }
        Ok(task.receipt_locked(&state))
    }

    /// 原调用者确认候选 Worker 集合已封闭。首尾两端检查在同一把锁内，
    /// 未曾启动的工位不需要伪造 CopyDone。已启动却仅掉线的工位可按原号续接。
    pub(crate) fn finish(&self, key: &Locator) -> Result<Receipt, Error> {
        let task = self.get(&key.binding, key.provider_origin)?;
        let mut state = task.state.lock().unwrap();
        task.expire(&mut state);
        match state.phase() {
            Phase::Completed => {}
            Phase::Open
                if state
                    .workers
                    .iter()
                    .all(|w| !w.open && (!w.begun || w.completed)) =>
            {
                state.sealed = true;
            }
            Phase::Open => return Err(Error::WorkerBusy),
            _ => return Err(Error::Closed),
        }
        Ok(task.receipt_locked(&state))
    }

    pub(crate) fn claim(
        &self,
        claims: &WorkerClaims,
        tenant: TenantId,
        timeline: TimelineId,
    ) -> Result<Stream, Error> {
        let task = self.get(&claims.binding, claims.provider_origin)?;
        if claims.aud != AUDIENCE
            || claims.binding.tenant_shard.tenant_id != tenant
            || claims.binding.timeline_id != timeline
            || claims.worker >= task.grant.workers
            || claims.exp > task.grant.expires_at
            || claims.exp <= unix_now()
        {
            return Err(Error::Conflict);
        }
        let slot = usize::from(claims.worker);
        {
            let mut state = task.state.lock().unwrap();
            task.expire(&mut state);
            if state.phase() != Phase::Open {
                return Err(Error::Closed);
            }
            let worker = &mut state.workers[slot];
            if worker.open || worker.completed {
                return Err(Error::WorkerBusy);
            }
            worker.open = true;
        }
        let access = Access {
            task,
            expires_at: claims.exp,
            completed: Arc::new(AtomicBool::new(false)),
            retired: Arc::new(AtomicBool::new(false)),
        };
        Ok(Stream {
            access,
            slot,
            begun: false,
            settled: false,
        })
    }
}

struct Task {
    grant: Grant,
    deadline: Instant,
    stop: CancellationToken,
    state: Mutex<TaskState>,
}

#[derive(Clone, Default)]
struct Worker {
    open: bool,
    begun: bool,
    completed: bool,
}

struct TaskState {
    workers: Vec<Worker>,
    cancelled: bool,
    sealed: bool,
    unconfirmed: bool,
    requests: u32,
    started: u64,
    initialized: u64,
    layer_bytes: u64,
    next_request: Instant,
}

impl TaskState {
    fn phase(&self) -> Phase {
        if self.unconfirmed {
            Phase::Unconfirmed
        } else if self.sealed || self.workers.iter().all(|worker| worker.completed) {
            Phase::Completed
        } else if !self.cancelled {
            Phase::Open
        } else if self.workers.iter().any(|worker| worker.open) {
            Phase::Cancelling
        } else {
            Phase::Cancelled
        }
    }
}

impl Task {
    fn expire(&self, state: &mut TaskState) {
        if Instant::now() >= self.deadline && state.phase() == Phase::Open {
            state.cancelled = true;
            self.stop.cancel();
        }
    }

    fn receipt(&self) -> Receipt {
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state);
        self.receipt_locked(&state)
    }

    fn receipt_locked(&self, state: &TaskState) -> Receipt {
        Receipt {
            protocol_version: 1,
            scope: "pageserver_prewarm_io",
            binding: self.grant.binding.clone(),
            provider_origin: self.grant.provider_origin,
            phase: state.phase(),
            workers_open: state.workers.iter().filter(|worker| worker.open).count() as u16,
            workers_completed: state
                .workers
                .iter()
                .filter(|worker| worker.completed)
                .count() as u16,
            requests_admitted: state.requests,
            layer_downloads_started: state.started,
            layer_downloads_initialized: state.initialized,
            layer_bytes_reserved: state.layer_bytes,
            host_release_authorized: false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Access {
    task: Arc<Task>,
    expires_at: u64,
    completed: Arc<AtomicBool>,
    retired: Arc<AtomicBool>,
}

impl Access {
    pub(crate) async fn stopped(&self) {
        let remaining = self.expires_at.saturating_sub(unix_now());
        tokio::select! {
            _ = self.task.stop.cancelled() => {},
            _ = sleep_until(self.task.deadline.min(Instant::now() + Duration::from_secs(remaining))) => {},
        }
    }

    pub(crate) fn client_completed(&self) {
        self.completed.store(true, Ordering::Release);
    }

    pub(crate) fn received_copy_done(&self) -> bool {
        self.completed.load(Ordering::Acquire)
    }

    pub(crate) async fn admit(
        &self,
        shard: TenantShardId,
        generation: Generation,
    ) -> Result<(), Error> {
        let task = &self.task;
        if shard != task.grant.binding.tenant_shard
            || generation != Generation::new(task.grant.binding.generation)
        {
            return Err(Error::Conflict);
        }
        let start = {
            let mut state = task.state.lock().unwrap();
            task.expire(&mut state);
            if !self.can_admit(&state) {
                return Err(Error::Closed);
            }
            if state.requests == task.grant.max_requests {
                return Err(Error::Exhausted);
            }
            let start = Instant::now().max(state.next_request);
            if start >= task.deadline {
                return Err(Error::Closed);
            }
            state.requests += 1;
            let qps = u64::from(task.grant.max_requests_per_second);
            state.next_request = start + Duration::from_nanos(1_000_000_000_u64.div_ceil(qps));
            start
        };
        tokio::select! {
            biased;
            _ = self.stopped() => Err(Error::Closed),
            _ = sleep_until(start) => {
                let state = task.state.lock().unwrap();
                if self.can_admit(&state) { Ok(()) } else { Err(Error::Closed) }
            },
        }
    }

    fn can_admit(&self, state: &TaskState) -> bool {
        state.phase() == Phase::Open
            && self.expires_at > unix_now()
            && !self.retired.load(Ordering::Acquire)
    }

    pub(crate) fn reserve_layer(&self, bytes: u64) -> Result<(), Error> {
        let task = &self.task;
        let mut state = task.state.lock().unwrap();
        task.expire(&mut state);
        if !self.can_admit(&state) {
            return Err(Error::Closed);
        }
        if bytes > task.grant.max_layer_bytes - state.layer_bytes {
            return Err(Error::Exhausted);
        }
        state.layer_bytes += bytes;
        Ok(())
    }
}

pub(crate) struct Stream {
    access: Access,
    slot: usize,
    begun: bool,
    settled: bool,
}

impl Stream {
    pub(crate) fn access(&self) -> Access {
        self.access.clone()
    }

    pub(crate) fn begin(&mut self) {
        let mut state = self.access.task.state.lock().unwrap();
        state.workers[self.slot].begun = true;
        self.begun = true;
    }

    pub(crate) fn settle(mut self, summary: DownloadSummary, clean: bool) {
        let task = &self.access.task;
        let mut state = task.state.lock().unwrap();
        self.access.retired.store(true, Ordering::Release);
        task.expire(&mut state);
        state.started += summary.started;
        state.initialized += summary.initialized;
        let complete = clean && !state.cancelled && self.access.received_copy_done();
        let worker = &mut state.workers[self.slot];
        worker.open = false;
        worker.completed = complete;
        if summary.started != summary.initialized {
            state.unconfirmed = true;
            task.stop.cancel();
        }
        self.settled = true;
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.settled {
            let task = &self.access.task;
            let mut state = task.state.lock().unwrap();
            self.access.retired.store(true, Ordering::Release);
            state.workers[self.slot].open = false;
            if self.begun {
                state.unconfirmed = true;
                task.stop.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(registry: &Registry, sequence: u64, workers: u16) -> Grant {
        let mut grant = Grant {
            binding: Binding {
                task_id: Uuid::nil(),
                operation_digest: "ab".repeat(32),
                compute_origin: Uuid::new_v4(),
                tenant_shard: TenantShardId::unsharded(TenantId::generate()),
                timeline_id: TimelineId::generate(),
                generation: 2,
                grant_sequence: sequence,
            },
            provider_origin: registry.origin(),
            workers,
            max_requests: 2,
            max_requests_per_second: 20,
            max_layer_bytes: 80,
            expires_at: unix_now() + 300,
        };
        grant.binding.task_id = grant.task_id();
        grant
    }

    fn locator(grant: &Grant) -> Locator {
        Locator {
            binding: grant.binding.clone(),
            provider_origin: grant.provider_origin,
        }
    }

    fn claims(grant: &Grant, worker: u16) -> WorkerClaims {
        WorkerClaims {
            binding: grant.binding.clone(),
            provider_origin: grant.provider_origin,
            worker,
            exp: grant.expires_at,
            aud: AUDIENCE.to_owned(),
        }
    }

    fn claim(registry: &Registry, grant: &Grant, worker: u16) -> Result<Stream, Error> {
        let c = claims(grant, worker);
        registry.claim(&c, c.binding.tenant_shard.tenant_id, c.binding.timeline_id)
    }

    fn empty() -> DownloadSummary {
        DownloadSummary {
            started: 0,
            initialized: 0,
        }
    }

    #[test]
    fn dsga_prewarm_task_identity_accepts_independent_registration_order() {
        let registry = Registry::new();
        let later = grant(&registry, 900, 1);
        let early = grant(&registry, 12, 1);
        assert_eq!(registry.register(later.clone()).unwrap().phase, Phase::Open);
        assert_eq!(registry.register(early.clone()).unwrap().phase, Phase::Open);
        let mut conflicted = early.clone();
        conflicted.binding.grant_sequence = 901;
        assert_eq!(registry.register(conflicted).err(), Some(Error::Conflict));
        let mut expired = grant(&registry, 1, 1);
        expired.expires_at = unix_now().saturating_sub(1);
        expired.binding.task_id = expired.task_id();
        assert_eq!(registry.register(expired).err(), Some(Error::Invalid));
        let closed = registry.cancel(&locator(&early)).unwrap();
        assert_eq!(closed.phase, Phase::Cancelled);
        assert_eq!(registry.register(early).unwrap().phase, Phase::Cancelled);
        assert_eq!(registry.observe(&locator(&later)).unwrap().phase, Phase::Open);
    }

    #[test]
    fn dsga_prewarm_task_identity_rejects_revival_after_receipt_collection() {
        let registry = Registry::new();
        let original = grant(&registry, 9, 1);
        registry.register(original.clone()).unwrap();
        assert_eq!(registry.cancel(&locator(&original)).unwrap().phase, Phase::Cancelled);
        let after_retention = original.expires_at + RECEIPT_RETENTION + 1;
        let mut later = grant(&registry, 1, 1);
        later.expires_at = after_retention + 300;
        later.binding.task_id = later.task_id();
        registry.register_at(later, after_retention).unwrap();
        assert_eq!(registry.observe(&locator(&original)).err(), Some(Error::Unknown));
        assert_eq!(registry.register_at(original.clone(), unix_now()).err(), Some(Error::Invalid));
        assert_eq!(registry.register_at(original.clone(), after_retention).err(), Some(Error::Invalid));
        let mut reused = original;
        reused.expires_at = after_retention + 300;
        assert_eq!(registry.register_at(reused.clone(), after_retention).err(), Some(Error::Invalid));
        assert_eq!(Registry::new().register_at(reused, after_retention).err(), Some(Error::Origin));
    }

    #[test]
    fn dsga_prewarm_task_identity_rejects_concurrent_conflicting_grants() {
        let registry = Arc::new(Registry::new());
        let grant = grant(&registry, 2, 1);
        let mut alias = grant.clone();
        alias.max_requests += 1;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let competing = {
            let registry = registry.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                registry.register(alias).unwrap_err()
            })
        };
        barrier.wait();
        registry.register(grant.clone()).unwrap();
        assert!(matches!(competing.join().unwrap(), Error::Conflict | Error::Invalid));
        assert_eq!(registry.register(grant).unwrap().phase, Phase::Open);
    }

    #[test]
    fn dsga_prewarm_task_identity_matches_original_management_wire() {
        let grant = Grant {
            binding: Binding {
                task_id: Uuid::nil(),
                operation_digest: "bc".repeat(32),
                compute_origin: "a4548b83-9c31-43e8-97de-74d1c8bb2312".parse().unwrap(),
                tenant_shard: format!("{}-0002", "da".repeat(16)).parse().unwrap(),
                timeline_id: "ab".repeat(16).parse().unwrap(),
                generation: 41,
                grant_sequence: 927,
            },
            provider_origin: "74472c56-916d-4ea6-9dc6-bcbc39376f27".parse().unwrap(),
            workers: 2,
            max_requests: 120,
            max_requests_per_second: 12,
            max_layer_bytes: 8192,
            expires_at: 1700000370,
        };
        assert_eq!(grant.task_id().to_string(), "2de31840-2569-896d-8df2-100f3b0fbcc5");
    }

    #[tokio::test(start_paused = true)]
    async fn dsga_prewarm_workers_share_quota_and_foreign_placement_is_untouched() {
        let registry = Registry::new();
        let original = grant(&registry, 1, 2);
        let foreign = grant(&registry, 2, 1);
        registry.register(original.clone()).unwrap();
        registry.register(foreign.clone()).unwrap();
        let worker0 = claim(&registry, &original, 0).unwrap();
        let worker1 = claim(&registry, &original, 1).unwrap();
        assert_eq!(
            claim(&registry, &original, 1).err(),
            Some(Error::WorkerBusy)
        );
        let scope = original.binding.tenant_shard;
        let generation = Generation::new(original.binding.generation);
        let access0 = worker0.access();
        let access1 = worker1.access();
        assert_eq!(
            access0
                .admit(foreign.binding.tenant_shard, generation)
                .await,
            Err(Error::Conflict)
        );
        assert_eq!(
            access0.admit(scope, generation.next()).await,
            Err(Error::Conflict)
        );
        access0.admit(scope, generation).await.unwrap();
        let since = Instant::now();
        access1.admit(scope, generation).await.unwrap();
        assert!(since.elapsed() >= Duration::from_millis(50));
        assert_eq!(
            access1.admit(scope, generation).await,
            Err(Error::Exhausted)
        );
        access0.reserve_layer(48).unwrap();
        access1.reserve_layer(32).unwrap();
        assert_eq!(access0.reserve_layer(1), Err(Error::Exhausted));
        let receipt = registry.observe(&locator(&original)).unwrap();
        assert_eq!(
            (receipt.requests_admitted, receipt.layer_bytes_reserved),
            (2, 80)
        );
        let foreign = registry.observe(&locator(&foreign)).unwrap();
        assert_eq!(
            (foreign.requests_admitted, foreign.layer_bytes_reserved),
            (0, 0)
        );
        worker0.settle(empty(), false);
        worker1.settle(empty(), false);
    }

    #[tokio::test(start_paused = true)]
    async fn dsga_prewarm_reconnect_keeps_original_usage_and_requires_copy_done() {
        let registry = Registry::new();
        let original = grant(&registry, 9, 2);
        let scope = original.binding.tenant_shard;
        let generation = Generation::new(original.binding.generation);
        registry.register(original.clone()).unwrap();
        let mut worker = claim(&registry, &original, 0).unwrap();
        worker.begin();
        let old_access = worker.access();
        old_access.admit(scope, generation).await.unwrap();
        old_access.reserve_layer(40).unwrap();
        worker.settle(
            DownloadSummary {
                started: 1,
                initialized: 1,
            },
            true,
        );
        assert_eq!(
            registry.observe(&locator(&original)).unwrap().phase,
            Phase::Open
        );
        assert_eq!(
            registry.finish(&locator(&original)).err(),
            Some(Error::WorkerBusy)
        );
        assert_eq!(old_access.reserve_layer(1), Err(Error::Closed));
        let mut foreign = original.clone();
        foreign.binding.operation_digest = "00".repeat(32);
        assert_eq!(
            registry.register(foreign.clone()).err(),
            Some(Error::Conflict)
        );
        assert_eq!(claim(&registry, &foreign, 0).err(), Some(Error::Conflict));
        assert_eq!(
            Registry::new().observe(&locator(&original)).err(),
            Some(Error::Origin)
        );
        assert_eq!(
            registry
                .register(original.clone())
                .unwrap()
                .requests_admitted,
            1
        );
        let worker = claim(&registry, &original, 0).unwrap();
        let access = worker.access();
        access.admit(scope, generation).await.unwrap();
        assert_eq!(access.admit(scope, generation).await, Err(Error::Exhausted));
        assert_eq!(access.reserve_layer(41), Err(Error::Exhausted));
        access.client_completed();
        worker.settle(empty(), true);
        assert_eq!(
            registry.finish(&locator(&original)).unwrap().phase,
            Phase::Completed
        );
        let receipt = registry.cancel(&locator(&original)).unwrap();
        assert_eq!(receipt.phase, Phase::Completed);
        assert_eq!(
            (
                receipt.requests_admitted,
                receipt.layer_downloads_initialized
            ),
            (2, 1)
        );
        assert!(!receipt.host_release_authorized);
        assert_eq!(claim(&registry, &original, 0).err(), Some(Error::Closed));
    }

    #[tokio::test(start_paused = true)]
    async fn dsga_prewarm_cancel_keeps_unconfirmed_work_and_prevents_successor_replay() {
        let registry = Registry::new();
        let original = grant(&registry, 1, 1);
        registry.register(original.clone()).unwrap();
        // 未开始 I/O 的 TLS 会话断开，可按同一原工位重连。
        drop(claim(&registry, &original, 0).unwrap());
        let mut worker = claim(&registry, &original, 0).unwrap();
        worker.begin();
        let access = worker.access();
        let key = locator(&original);
        assert_eq!(registry.cancel(&key).unwrap().phase, Phase::Cancelling);
        access.stopped().await;
        assert_eq!(access.reserve_layer(1), Err(Error::Closed));
        assert_eq!(claim(&registry, &original, 0).err(), Some(Error::Closed));
        worker.settle(
            DownloadSummary {
                started: 1,
                initialized: 0,
            },
            true,
        );
        let receipt = registry.cancel(&key).unwrap();
        assert_eq!(receipt.phase, Phase::Unconfirmed);
        assert_eq!(receipt.layer_downloads_initialized, 0);
        assert!(!receipt.host_release_authorized);
    }
}
